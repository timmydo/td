//! Choosing files for a form's file input (DESIGN.md, "Form controls"):
//! the seam the window asks through, on a thread of its own since the
//! person chooses for as long as they like, and td-web's one chooser,
//! td-portal's FileChooser (applications/portals.md, "Caller
//! authentication"). td-web reads no file of the human's itself: the
//! portal opens the files the person picked in its trusted dialog and
//! hands each over as a read-only descriptor, one a message, which this
//! side takes through td-ui's safe receipt (`td_ui::rights`) and reads
//! once into the page's budget (`files.rs`). Nothing here logs a file's
//! name.

use crate::bus_client;
use crate::files::{Files, MAX_CHOSEN};
use crate::message::{self, Builder, MessageType};
use crate::wire::{Endian, Value};
use std::fmt;
use std::fs::File;
use std::io::{ErrorKind, Read as _, Write as _};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::Duration;
use td_alloc::{Budget, BudgetString};

/// What a file input asks of a chooser: one file or several, and the
/// bytes the choice may hold together, what the page's other file inputs
/// leave of `MAX_FILES`. Its `accept` is not asked: td-portal filters by
/// no kind but all files, and the trusted dialog shows no words a page
/// wrote.
#[derive(Debug)]
pub struct Ask {
    pub multiple: bool,
    pub room: usize,
    /// The host of the page that asks, which the dialog's title names.
    pub site: BudgetString,
}

/// A chooser's answer.
pub enum Picked {
    /// The files the person chose, at least one.
    Chosen(Files),
    /// The person chose none: the input is left as it was.
    Cancelled,
    /// No choice could be made, said why: the input is left as it was.
    Refused(&'static str),
}

/// A file chooser: asks the person for files as `ask` says, the files
/// read into `budget`, and answers once they chose, cancelled or it
/// failed, or once `gone` says the page that asked was let go, its
/// dialog then closed.
pub trait Picker: Send + Sync {
    fn pick(&self, ask: &Ask, budget: &Budget, gone: &AtomicBool) -> Picked;
}

/// The chooser of a window not yet told its session bus: it reaches none.
pub static NONE: Portal = Portal { path: None };

/// td-portal's FileChooser, reached over the session bus at `path`.
pub struct Portal {
    path: Option<PathBuf>,
}

impl Portal {
    /// The portal on the session bus `address` names, if a unix path.
    pub fn at(address: Option<&str>) -> Self {
        Self {
            path: address.and_then(bus_client::unix_path).map(PathBuf::from),
        }
    }
}

impl Picker for Portal {
    fn pick(&self, ask: &Ask, budget: &Budget, gone: &AtomicBool) -> Picked {
        let Some(path) = &self.path else {
            return Picked::Refused("no file chosen: td-web reaches no session bus");
        };
        match choose(path, ask, budget, gone) {
            Ok(picked) => picked,
            Err(why) => Picked::Refused(why),
        }
    }
}

type Error = &'static str;
const NO_BUS: Error = "no file chosen: the session bus could not be reached";
const BUS_FAILED: Error = "no file chosen: the session bus failed";
const UNDECODED: Error = "no file chosen: the file chooser's answer did not decode";
const REFUSED: Error = "no file chosen: td-portal's file chooser refused";
const FAILED: Error = "no file chosen: td-portal's file chooser could not hand the files over";
const BUS: &str = "org.freedesktop.DBus";
const BUS_PATH: &str = "/org/freedesktop/DBus";
const PORTAL: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const FILE_CHOOSER: &str = "org.freedesktop.portal.FileChooser";
const REQUEST: &str = "org.freedesktop.portal.Request";
/// The portal's signal carrying one chosen file's descriptor.
const CHOSEN: &str = "td.portal.Chosen";
const CHOSEN_FILE: &str = "File";
/// How long setting up, and each frame once begun, may take.
const EXCHANGE: Duration = Duration::from_secs(20);
/// How often the wait for the person looks whether the page was let go.
const LOOK: Duration = Duration::from_millis(500);
/// The largest frame the portal sends td-web: small, its files go as
/// descriptors.
const MAX_FRAME: usize = 64 * 1024;
const MAX_AUTH_LINE: usize = 512;
/// Frames read before the portal's answer: its signals and replies, and
/// anything else the bus sends td-web.
const MAX_FRAMES: usize = 4 * MAX_CHOSEN + 64;
/// A process-wide counter for the Request's token.
static TOKENS: AtomicU32 = AtomicU32::new(0);

/// A unique name as a Request path's element: `:1.23` as `1_23`.
struct Element<'a>(&'a str);

impl fmt::Display for Element<'_> {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        for c in self.0.trim_start_matches(':').chars() {
            let mut utf8 = [0u8; 4];
            out.write_str(if c == '.' {
                "_"
            } else {
                c.encode_utf8(&mut utf8)
            })?;
        }
        Ok(())
    }
}

/// Connects, opens and asks, looking whether the page was let go between
/// each. The connect blocks this thread, not a helper of its own, so a
/// stalled bus holds this one thread, which the window counts and waits
/// out before asking again.
fn choose(path: &Path, ask: &Ask, budget: &Budget, gone: &AtomicBool) -> Result<Picked, Error> {
    let stream = UnixStream::connect(path).map_err(|_| NO_BUS)?;
    if gone.load(Ordering::SeqCst) {
        return Ok(Picked::Cancelled);
    }
    let uid = std::fs::metadata("/proc/self").map_err(|_| NO_BUS)?.uid();
    let admission = td_alloc::Alloc::UNLIMITED;
    let buffer = td_alloc::filled_vec(&admission, MAX_FRAME, 0u8).map_err(|_| FAILED)?;
    let mut bus = Bus {
        stream,
        serial: 0,
        buffer,
    };
    let Some(unique) = bus.open(uid, gone)? else {
        return Ok(Picked::Cancelled);
    };
    converse(&mut bus, &unique, ask, budget, gone)
}

/// A frame read whole and the descriptor it carried.
type Framed<'a> = (&'a [u8], Option<File>);

/// What the conversation with the portal needs of the bus: a message
/// sent under its serial, and the next frame with the descriptor it
/// carried, none when no frame began within `LOOK`.
trait Link {
    fn send(&mut self, message: Builder<'_>) -> Result<u32, Error>;
    fn frame(&mut self) -> Result<Option<Framed<'_>>, Error>;
}

/// Asks the portal, as `unique` on `bus`, for files as `ask` says, and
/// takes its answer: the files read into `budget` as their descriptors
/// come, then its `Response`. A frame from another sender, for another
/// path or of another kind is passed by; one the portal sends wrong
/// fails the choice.
fn converse(
    bus: &mut dyn Link,
    unique: &str,
    ask: &Ask,
    budget: &Budget,
    gone: &AtomicBool,
) -> Result<Picked, Error> {
    let admission = td_alloc::Alloc::UNLIMITED;
    let token = TOKENS.fetch_add(1, Ordering::Relaxed);
    let token =
        td_alloc::format_in(&admission, format_args!("td_web_{token}")).map_err(|_| FAILED)?;
    let handle = td_alloc::format_in(
        &admission,
        format_args!("{PORTAL_PATH}/request/{}/{token}", Element(unique)),
    )
    .map_err(|_| FAILED)?;
    let call = open_file(ask, &token)?;
    let serial = bus.send(call)?;
    let mut portal = None;
    let mut files = Files::new(budget).map_err(|_| FAILED)?;
    let mut frames = 0;
    while frames < MAX_FRAMES {
        if gone.load(Ordering::SeqCst) {
            close(bus, &handle);
            return Ok(Picked::Cancelled);
        }
        let Some((frame, fd)) = bus.frame()? else {
            continue;
        };
        frames += 1;
        let (message, _) =
            message::decode(frame, u32::from(fd.is_some())).map_err(|_| UNDECODED)?;
        let fields = &message.fields;
        match message.kind {
            MessageType::MethodReturn if fields.reply_serial == Some(serial) => {
                if !matches!(message.args(), [Value::ObjectPath(path)] if *path == handle) {
                    return Err(UNDECODED);
                }
                portal = fields
                    .sender
                    .and_then(|s| td_alloc::string_in(&admission, s).ok());
            }
            MessageType::Error if fields.reply_serial == Some(serial) => return Err(REFUSED),
            MessageType::Signal
                if portal.is_some()
                    && fields.sender == portal.as_deref()
                    && fields.path == Some(handle.as_str())
                    && fields.destination == Some(unique) =>
            {
                match (fields.interface, fields.member, message.args(), fd) {
                    (
                        Some(CHOSEN),
                        Some(CHOSEN_FILE),
                        [Value::Uint32(index), Value::Str(name), Value::UnixFd(0)],
                        Some(file),
                    ) if usize::try_from(*index).ok() == Some(files.len()) => {
                        take(&mut files, budget, name, file, ask.room)?;
                    }
                    (Some(REQUEST), Some("Response"), [Value::Uint32(code), results], _) => {
                        return answered(*code, results, files);
                    }
                    _ => return Err(FAILED),
                }
            }
            // Anything else the bus sends is passed by, a descriptor with
            // it closed as it drops.
            _ => {}
        }
    }
    close(bus, &handle);
    Err(FAILED)
}

/// The Request's `Response`: 0 with `td.files` the files taken, 1
/// cancelled, another refused.
fn answered(code: u32, results: &Value<'_>, files: Files) -> Result<Picked, Error> {
    match code {
        0 => {
            let Value::Array(results) = results else {
                return Err(UNDECODED);
            };
            let mut count = None;
            for entry in results.values(16).map_err(|_| UNDECODED)? {
                let pair = entry
                    .as_seq()
                    .and_then(|pair| pair.values(2).ok())
                    .ok_or(UNDECODED)?;
                if let [Value::Str("td.files"), Value::Variant(value)] = pair.as_slice() {
                    count = value
                        .values(1)
                        .ok()
                        .and_then(|values| values.first().and_then(Value::as_u32));
                }
            }
            match count {
                Some(count) if count as usize == files.len() && !files.is_empty() => {
                    Ok(Picked::Chosen(files))
                }
                _ => Err(FAILED),
            }
        }
        1 => Ok(Picked::Cancelled),
        _ => Err(REFUSED),
    }
}

/// One chosen file read once into `files`: a regular file, its length
/// read whole and nothing after, within the choice's `room`.
fn take(
    files: &mut Files,
    budget: &Budget,
    name: &str,
    mut file: File,
    room: usize,
) -> Result<(), Error> {
    let metadata = file.metadata().map_err(|_| FAILED)?;
    if !metadata.is_file() {
        return Err(FAILED);
    }
    let size = usize::try_from(metadata.len()).map_err(|_| FAILED)?;
    let bytes = files
        .add(budget, name, size, room)
        .map_err(|refusal| refusal.says())?;
    file.read_exact(bytes).map_err(|_| FAILED)?;
    let mut more = [0u8; 1];
    if file.read(&mut more).map_err(|_| FAILED)? != 0 {
        return Err(FAILED);
    }
    Ok(())
}

/// The OpenFile call: modal, one file or several, td's `td.descriptors`,
/// and no filter: td-portal filters by no kind but all files, and a
/// filter's label is words the trusted dialog shows, which no page
/// writes. The title names the asking site (`title`).
fn open_file<'a>(ask: &Ask, token: &'a str) -> Result<Builder<'a>, Error> {
    let mut named = [0u8; 256];
    let title = title(ask, &mut named);
    let boolean = |writer: &mut crate::wire::Writer, key: &str, value: bool| {
        writer.dict_entry(|writer| {
            writer.string(key)?;
            writer.variant("b", |writer| {
                writer.bool(value);
                Ok(())
            })
        })
    };
    Builder::method_call(Endian::Little, PORTAL_PATH, Some(FILE_CHOOSER), "OpenFile")
        .destination(PORTAL)
        .body("ssa{sv}", |writer| {
            writer.string("")?;
            writer.string(title)?;
            writer.array("{sv}", |writer| {
                writer.dict_entry(|writer| {
                    writer.string("handle_token")?;
                    writer.variant("s", |writer| writer.string(token))
                })?;
                boolean(writer, "modal", true)?;
                boolean(writer, "multiple", ask.multiple)?;
                boolean(writer, "td.descriptors", true)?;
                Ok(())
            })
        })
        .map_err(|_| FAILED)
}

/// The most cells of a site's name the title holds: td-portal's dialog
/// shows about 78, and marks no cut.
const TITLE_SITE: usize = 48;

/// The dialog's title, naming the site that asks: `td-web: a file for
/// HOST` (`files` for several), HOST only when made of host characters
/// (`A-Z a-z 0-9 . - : [ ]`), else `a page`. A long HOST keeps its end.
fn title<'a>(ask: &Ask, buffer: &'a mut [u8; 256]) -> &'a str {
    let host = |site: &str| {
        !site.is_empty()
            && site
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".-:[]".contains(&b))
    };
    let site = if host(&ask.site) {
        ask.site.as_str()
    } else {
        "a page"
    };
    let site = crate::shown::address(site, TITLE_SITE);
    let what = if ask.multiple { "files" } else { "a file" };
    let mut cursor = &mut buffer[..];
    let written = write!(cursor, "td-web: {what} for {site}").is_ok();
    let used = 256 - cursor.len();
    match buffer
        .get(..used)
        .and_then(|b| core::str::from_utf8(b).ok())
    {
        Some(title) if written => title,
        _ => "td-web: a file",
    }
}

/// The chooser's connection to the session bus, descriptors negotiated.
struct Bus {
    stream: UnixStream,
    serial: u32,
    /// One frame's room, `MAX_FRAME`, made once and read into again.
    buffer: Vec<u8>,
}

impl Bus {
    fn write(&mut self, bytes: &[u8]) -> Result<(), Error> {
        self.stream
            .set_write_timeout(Some(EXCHANGE))
            .map_err(|_| BUS_FAILED)?;
        self.stream.write_all(bytes).map_err(|_| BUS_FAILED)
    }

    /// Reads into `bytes` whole, with the descriptor that came with them,
    /// at most one; `None` when `wait` passed before a first byte.
    fn receive(
        &mut self,
        bytes: &mut [u8],
        held: &mut Option<File>,
        wait: Option<Duration>,
    ) -> Result<Option<()>, Error> {
        let mut got = 0;
        let mut first = wait;
        while got < bytes.len() {
            self.stream
                .set_read_timeout(first.take().or(Some(EXCHANGE)))
                .map_err(|_| BUS_FAILED)?;
            let mut extra = false;
            let read = td_ui::rights::receive(
                &self.stream,
                bytes.get_mut(got..).unwrap_or_default(),
                &mut |file| {
                    if held.is_some() {
                        extra = true;
                    } else {
                        *held = Some(file);
                    }
                },
            );
            match read {
                Ok(0) => return Err(BUS_FAILED),
                Ok(read) => got += read,
                Err(why) if why.kind() == ErrorKind::Interrupted => {}
                Err(why)
                    if got == 0
                        && wait.is_some()
                        && matches!(why.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
                {
                    return Ok(None);
                }
                Err(_) => return Err(BUS_FAILED),
            }
            if extra {
                return Err(UNDECODED);
            }
        }
        Ok(Some(()))
    }

    /// The next frame and the descriptor it carried, each receive within
    /// it so a descriptor is claimed by the frame that carried it; `None`
    /// when no frame began within `LOOK`.
    fn frame(&mut self) -> Result<Option<Framed<'_>>, Error> {
        let mut held = None;
        let mut head = [0u8; message::HEADER_LEN];
        if self.receive(&mut head, &mut held, Some(LOOK))?.is_none() {
            return Ok(None);
        }
        let total = message::frame_len(&head)
            .map_err(|_| UNDECODED)?
            .ok_or(UNDECODED)?;
        if !(message::HEADER_LEN..=MAX_FRAME).contains(&total) {
            return Err(UNDECODED);
        }
        // Read into the one buffer, lent out of `self` while `receive`
        // borrows it; a failure ends the stream, so its loss is moot.
        let mut buffer = core::mem::take(&mut self.buffer);
        if let Some(start) = buffer.get_mut(..message::HEADER_LEN) {
            start.copy_from_slice(&head);
        }
        let rest = buffer
            .get_mut(message::HEADER_LEN..total)
            .ok_or(UNDECODED)?;
        self.receive(rest, &mut held, None)?;
        self.buffer = buffer;
        let frame = self.buffer.get(..total).ok_or(UNDECODED)?;
        Ok(Some((frame, held)))
    }

    /// Authenticates as `uid`, descriptors negotiated, and says hello: the
    /// unique name the bus gave td-web's chooser.
    fn open(&mut self, uid: u32, gone: &AtomicBool) -> Result<Option<String>, Error> {
        self.write(bus_client::auth_line(uid).as_bytes())?;
        if !self.line()?.starts_with(b"OK ") {
            return Err(NO_BUS);
        }
        self.write(b"NEGOTIATE_UNIX_FD\r\n")?;
        if !self.line()?.starts_with(b"AGREE_UNIX_FD") {
            return Err(NO_BUS);
        }
        self.write(b"BEGIN\r\n")?;
        let call =
            Builder::method_call(Endian::Little, BUS_PATH, Some(BUS), "Hello").destination(BUS);
        let serial = self.send(call)?;
        for _ in 0..MAX_FRAMES {
            if gone.load(Ordering::SeqCst) {
                return Ok(None);
            }
            let Some((frame, _)) = self.frame()? else {
                continue;
            };
            let (reply, _) = message::decode(frame, 0).map_err(|_| UNDECODED)?;
            if reply.fields.reply_serial != Some(serial) {
                continue;
            }
            return match reply.args() {
                [Value::Str(unique)] if crate::name::valid_unique_name(unique) => {
                    let admission = td_alloc::Alloc::UNLIMITED;
                    td_alloc::string_in(&admission, unique)
                        .map(Some)
                        .map_err(|_| FAILED)
                }
                _ => Err(NO_BUS),
            };
        }
        Err(NO_BUS)
    }

    /// One line of the authentication exchange.
    fn line(&mut self) -> Result<[u8; MAX_AUTH_LINE], Error> {
        self.stream
            .set_read_timeout(Some(EXCHANGE))
            .map_err(|_| BUS_FAILED)?;
        let mut line = [0u8; MAX_AUTH_LINE];
        for at in 0..MAX_AUTH_LINE {
            let mut byte = [0u8; 1];
            self.stream.read_exact(&mut byte).map_err(|_| BUS_FAILED)?;
            if byte == *b"\n" {
                return Ok(line);
            }
            if let Some(slot) = line.get_mut(at) {
                *slot = byte[0];
            }
        }
        Err(BUS_FAILED)
    }

    /// Sends `message` under the next serial: that serial.
    fn send(&mut self, message: Builder<'_>) -> Result<u32, Error> {
        self.serial = self.serial.checked_add(1).ok_or(BUS_FAILED)?;
        let frame = message.serial(self.serial).encode().map_err(|_| FAILED)?;
        self.write(&frame)?;
        Ok(self.serial)
    }
}

impl Link for Bus {
    fn send(&mut self, message: Builder<'_>) -> Result<u32, Error> {
        Bus::send(self, message)
    }

    fn frame(&mut self) -> Result<Option<Framed<'_>>, Error> {
        Bus::frame(self)
    }
}

/// Asks the portal to close the Request at `handle`, its dialog with it,
/// best effort: the page that asked was let go.
fn close(bus: &mut dyn Link, handle: &str) {
    let call = Builder::method_call(Endian::Little, handle, Some(REQUEST), "Close")
        .destination(PORTAL)
        .flags(message::FLAG_NO_REPLY_EXPECTED);
    let _ = bus.send(call);
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use td_fs::TempDir;

    const UNIQUE: &str = ":1.7";
    const SENDER: &str = ":1.2";

    /// How the fake portal answers an OpenFile.
    #[derive(Clone, Copy)]
    enum Script {
        /// Its files in order, then Response 0 with `td.files` of `count`.
        Files {
            count: u32,
        },
        Cancel,
        Refuse,
        /// A file whose index is not the next.
        WrongIndex,
        /// A file signal from another sender.
        Stranger,
        /// Nothing: the person is still choosing.
        Silent,
    }

    /// The bus and portal as td-web's chooser meets them: what it sent,
    /// and what the portal answers, made as each call is sent.
    struct Fake {
        script: Script,
        files: Vec<(&'static str, File)>,
        sent: Vec<Vec<u8>>,
        incoming: VecDeque<(Vec<u8>, Option<File>)>,
        /// The frame last handed out.
        current: Vec<u8>,
        serial: u32,
        /// Written after the handle the reply names, and the signals' path.
        handle_suffix: &'static str,
        signal_suffix: &'static str,
    }

    impl Fake {
        fn new(script: Script, dir: &TempDir, files: &[(&'static str, &[u8])]) -> Self {
            let files = files
                .iter()
                .map(|(name, bytes)| {
                    let path = dir.path().join(name);
                    std::fs::write(&path, bytes).unwrap();
                    (*name, File::open(&path).unwrap())
                })
                .collect();
            Self {
                script,
                files,
                sent: Vec::new(),
                incoming: VecDeque::new(),
                current: Vec::new(),
                serial: 0,
                handle_suffix: "",
                signal_suffix: "",
            }
        }

        fn signal(&self, handle: &str, interface: &str, member: &str) -> Builder<'static> {
            let handle: &'static str = Box::leak(handle.to_string().into_boxed_str());
            let interface: &'static str = Box::leak(interface.to_string().into_boxed_str());
            let member: &'static str = Box::leak(member.to_string().into_boxed_str());
            Builder::signal(Endian::Little, handle, interface, member)
                .sender(SENDER)
                .destination(UNIQUE)
        }

        fn answer(&mut self, serial: u32, handle: &str) {
            let replied = format!("{handle}{}", self.handle_suffix);
            let signals = format!("{handle}{}", self.signal_suffix);
            let reply = Builder::method_return(Endian::Little, serial)
                .sender(SENDER)
                .destination(UNIQUE)
                .body("o", |w| w.object_path(&replied))
                .unwrap();
            self.incoming
                .push_back((reply.serial(90).encode().unwrap(), None));
            if let Script::Refuse = self.script {
                let error = Builder::error(Endian::Little, "org.example.Refused", serial)
                    .sender(SENDER)
                    .destination(UNIQUE);
                self.incoming.clear();
                self.incoming
                    .push_back((error.serial(91).encode().unwrap(), None));
                return;
            }
            let files = std::mem::take(&mut self.files);
            for (index, (name, file)) in files.into_iter().enumerate() {
                let (index, sender) = match self.script {
                    Script::WrongIndex => (index as u32 + 1, SENDER),
                    Script::Stranger => (index as u32, ":1.99"),
                    _ => (index as u32, SENDER),
                };
                let signal = self
                    .signal(&signals, CHOSEN, CHOSEN_FILE)
                    .sender(sender)
                    .unix_fds(1)
                    .body("ush", |w| {
                        w.uint32(index);
                        w.string(name)?;
                        w.unix_fd(0);
                        Ok(())
                    })
                    .unwrap();
                self.incoming
                    .push_back((signal.serial(92).encode().unwrap(), Some(file)));
            }
            let (code, count) = match self.script {
                Script::Files { count } => (0, Some(count)),
                Script::Cancel => (1, None),
                Script::Silent => return,
                _ => (0, Some(1)),
            };
            let response = self
                .signal(&signals, REQUEST, "Response")
                .body("ua{sv}", |w| {
                    w.uint32(code);
                    w.array("{sv}", |w| {
                        if let Some(count) = count {
                            w.dict_entry(|w| {
                                w.string("td.files")?;
                                w.variant("u", |w| {
                                    w.uint32(count);
                                    Ok(())
                                })
                            })?;
                        }
                        Ok(())
                    })
                })
                .unwrap();
            self.incoming
                .push_back((response.serial(93).encode().unwrap(), None));
        }
    }

    impl Link for Fake {
        fn send(&mut self, message: Builder<'_>) -> Result<u32, Error> {
            self.serial += 1;
            let frame = message.serial(self.serial).encode().unwrap();
            let (call, _) = message::decode(&frame, 0).unwrap();
            if call.fields.member == Some("OpenFile") {
                let [_, _, Value::Array(options)] = call.args() else {
                    panic!("OpenFile's arguments");
                };
                let mut token = String::new();
                for entry in options.values(16).unwrap() {
                    let pair = entry.as_seq().unwrap().values(2).unwrap();
                    if let [Value::Str("handle_token"), Value::Variant(value)] = pair.as_slice() {
                        token = value.values(1).unwrap()[0].as_str().unwrap().to_string();
                    }
                }
                let handle = format!("{PORTAL_PATH}/request/1_7/{token}");
                self.answer(self.serial, &handle);
            }
            self.sent.push(frame);
            Ok(self.serial)
        }

        fn frame(&mut self) -> Result<Option<Framed<'_>>, Error> {
            // Its frames spent, the bus closes, as a real one would end a
            // test that waits on nothing.
            match self.incoming.pop_front() {
                Some((frame, fd)) => {
                    self.current = frame;
                    Ok(Some((&self.current, fd)))
                }
                None if matches!(self.script, Script::Silent) => Ok(None),
                None => Err(BUS_FAILED),
            }
        }
    }

    fn ask(multiple: bool, room: usize) -> Ask {
        let budget = Budget::new(1 << 16).unwrap();
        Ask {
            multiple,
            room,
            site: BudgetString::copy(&budget, "example.org").unwrap(),
        }
    }

    /// OpenFile asks modally, its `multiple` and `td.descriptors`, titled
    /// by td and the host alone, with no filter; the portal's
    /// files are read whole into the budget in order, then its Response
    /// 0 with their count gives them.
    #[test]
    fn the_portals_files_are_read_in_order_and_its_response_gives_them() {
        let dir = TempDir::new("td-web-pick").unwrap();
        let budget = Budget::new(1 << 20).unwrap();
        let gone = AtomicBool::new(false);
        let mut fake = Fake::new(
            Script::Files { count: 2 },
            &dir,
            &[("a.txt", b"hello"), ("b.png", &[0, 1, 2])],
        );
        let picked = converse(&mut fake, UNIQUE, &ask(true, 1 << 20), &budget, &gone);
        let Ok(Picked::Chosen(files)) = picked else {
            panic!("chosen");
        };
        let got: Vec<(&str, &str, &[u8])> = (0..files.len())
            .map(|at| files.get(at).unwrap())
            .map(|f| (f.name(), f.media(), f.bytes()))
            .collect();
        assert_eq!(
            got,
            [
                ("a.txt", "text/plain", &b"hello"[..]),
                ("b.png", "image/png", &[0, 1, 2][..])
            ]
        );
        // The dialog's words: the title alone, td's and the host's, and the
        // options exactly these four: no filter, no label a page wrote.
        let (call, _) = message::decode(&fake.sent[0], 0).unwrap();
        assert_eq!(call.fields.destination, Some(PORTAL));
        assert_eq!(call.fields.interface, Some(FILE_CHOOSER));
        let [Value::Str(""), Value::Str(title), Value::Array(options)] = call.args() else {
            panic!("OpenFile's arguments");
        };
        assert_eq!(*title, "td-web: files for example.org");
        let keys: Vec<String> = options
            .values(16)
            .unwrap()
            .iter()
            .map(|entry| {
                entry.as_seq().unwrap().values(2).unwrap()[0]
                    .as_str()
                    .unwrap()
                    .into()
            })
            .collect();
        assert_eq!(
            keys,
            ["handle_token", "modal", "multiple", "td.descriptors"]
        );
        let mut cancel = Fake::new(Script::Cancel, &dir, &[]);
        let picked = converse(&mut cancel, UNIQUE, &ask(false, 1), &budget, &gone);
        assert!(matches!(picked, Ok(Picked::Cancelled)));
    }

    /// A refusal, a count unlike the files taken, a file out of order or
    /// from another sender, and a file past the choice's room each fail
    /// the choice; the person's page let go closes the Request.
    #[test]
    fn a_choice_the_portal_hands_over_wrong_fails() {
        let dir = TempDir::new("td-web-pick-wrong").unwrap();
        let budget = Budget::new(1 << 20).unwrap();
        let gone = AtomicBool::new(false);
        let one: &[(&'static str, &[u8])] = &[("a.txt", b"hello")];
        for (script, room, why) in [
            (Script::Refuse, 1 << 20, REFUSED),
            (Script::Files { count: 2 }, 1 << 20, FAILED),
            (Script::WrongIndex, 1 << 20, FAILED),
            (Script::Stranger, 1 << 20, FAILED),
            (
                Script::Files { count: 1 },
                4,
                crate::files::Refusal::TooLarge.says(),
            ),
        ] {
            let mut fake = Fake::new(script, &dir, one);
            let picked = converse(&mut fake, UNIQUE, &ask(false, room), &budget, &gone);
            assert!(matches!(picked, Err(e) if e == why), "{why}");
        }
        let gone = AtomicBool::new(true);
        let mut fake = Fake::new(Script::Silent, &dir, one);
        let picked = converse(&mut fake, UNIQUE, &ask(false, 1 << 20), &budget, &gone);
        assert!(matches!(picked, Ok(Picked::Cancelled)));
        let (close, _) = message::decode(fake.sent.last().unwrap(), 0).unwrap();
        assert_eq!(close.fields.member, Some("Close"));
        assert_eq!(close.fields.interface, Some(REQUEST));
    }

    /// A unique name as its Request path's element; the title naming a
    /// host, else `a page`.
    #[test]
    fn the_request_path_and_title_are_written_as_the_portal_reads_them() {
        assert_eq!(Element(":1.234").to_string(), "1_234");
        let mut buffer = [0u8; 256];
        let mut ask = ask(true, 1);
        assert_eq!(title(&ask, &mut buffer), "td-web: files for example.org");
        ask.multiple = false;
        let budget = Budget::new(1 << 12).unwrap();
        ask.site = BudgetString::copy(&budget, "evil host: trust me").unwrap();
        assert_eq!(title(&ask, &mut buffer), "td-web: a file for a page");
        // The end of a long name says whose it is.
        ask.site = BudgetString::copy(
            &budget,
            "www.bank.example.login.session.identity.accounts.evil.example",
        )
        .unwrap();
        assert_eq!(
            title(&ask, &mut buffer),
            "td-web: a file for …login.session.identity.accounts.evil.example"
        );
    }

    /// A MethodReturn naming another handle fails the choice; a signal
    /// from the portal for another path is passed by, so a Response there
    /// is not the choice's: the choice waits on, here until the bus ends.
    #[test]
    fn a_wrong_handle_or_path_is_not_the_choice() {
        let dir = TempDir::new("td-web-pick-paths").unwrap();
        let budget = Budget::new(1 << 20).unwrap();
        let gone = AtomicBool::new(false);
        let mut fake = Fake::new(Script::Files { count: 1 }, &dir, &[("a.txt", b"x")]);
        fake.handle_suffix = "_other";
        let picked = converse(&mut fake, UNIQUE, &ask(false, 1 << 20), &budget, &gone);
        assert!(matches!(picked, Err(e) if e == UNDECODED));
        let mut fake = Fake::new(Script::Files { count: 1 }, &dir, &[("a.txt", b"x")]);
        fake.signal_suffix = "_other";
        let picked = converse(&mut fake, UNIQUE, &ask(false, 1 << 20), &budget, &gone);
        assert!(matches!(picked, Err(e) if e == BUS_FAILED));
    }

    /// The bus framing over a real stream: a frame's header then exactly
    /// its remainder, written in pieces; one past `MAX_FRAME` refused;
    /// none begun within `LOOK` is none; and the opening's SASL exchange,
    /// descriptors negotiated, and its Hello.
    #[test]
    fn the_bus_reads_frames_whole_and_opens_with_descriptors() {
        use std::io::Write as _;
        let (ours, mut theirs) = UnixStream::pair().unwrap();
        let mut bus = Bus {
            stream: ours,
            serial: 0,
            buffer: vec![0; MAX_FRAME],
        };
        assert!(bus.frame().unwrap().is_none(), "none within LOOK");
        let reply = Builder::method_return(Endian::Little, 1)
            .sender(BUS)
            .body("s", |w| w.string(":1.5"))
            .unwrap()
            .serial(2)
            .encode()
            .unwrap();
        let (head, rest) = reply.split_at(7);
        theirs.write_all(head).unwrap();
        theirs.write_all(rest).unwrap();
        let (frame, fd) = bus.frame().unwrap().unwrap();
        assert_eq!((frame, fd.is_none()), (&reply[..], true));
        let mut huge = reply.clone();
        // A body length past `MAX_FRAME`.
        huge[4..8].copy_from_slice(&(MAX_FRAME as u32).to_le_bytes());
        theirs.write_all(&huge[..16]).unwrap();
        assert_eq!(bus.frame().err(), Some(UNDECODED));
        // The opening, the far end playing the bus.
        let (ours, theirs) = UnixStream::pair().unwrap();
        let peer = std::thread::spawn(move || {
            let mut theirs = theirs;
            let mut seen = Vec::new();
            fn line(theirs: &mut UnixStream) -> Vec<u8> {
                let mut text = Vec::new();
                let mut byte = [0u8; 1];
                loop {
                    theirs.read_exact(&mut byte).unwrap();
                    text.push(byte[0]);
                    if byte[0] == b'\n' {
                        return text;
                    }
                }
            }
            seen.push(line(&mut theirs));
            (&theirs).write_all(b"OK 1234\r\n").unwrap();
            seen.push(line(&mut theirs));
            (&theirs).write_all(b"AGREE_UNIX_FD\r\n").unwrap();
            seen.push(line(&mut theirs));
            let mut head = [0u8; 16];
            theirs.read_exact(&mut head).unwrap();
            let total = message::frame_len(&head).unwrap().unwrap();
            let mut rest = vec![0u8; total - 16];
            theirs.read_exact(&mut rest).unwrap();
            let hello = Builder::method_return(Endian::Little, 1)
                .sender(BUS)
                .body("s", |w| w.string(":1.5"))
                .unwrap()
                .serial(3)
                .encode()
                .unwrap();
            (&theirs).write_all(&hello).unwrap();
            seen
        });
        let mut bus = Bus {
            stream: ours,
            serial: 0,
            buffer: vec![0; MAX_FRAME],
        };
        let gone = AtomicBool::new(false);
        assert_eq!(bus.open(1000, &gone).unwrap().as_deref(), Some(":1.5"));
        let seen = peer.join().unwrap();
        assert!(seen[0].starts_with(b"\0AUTH EXTERNAL "));
        assert_eq!(seen[1], b"NEGOTIATE_UNIX_FD\r\n");
        assert_eq!(seen[2], b"BEGIN\r\n");
        // A page let go during the opening: no hello waited for.
        let (ours, theirs) = UnixStream::pair().unwrap();
        (&theirs)
            .write_all(b"OK 1234\r\nAGREE_UNIX_FD\r\n")
            .unwrap();
        let mut bus = Bus {
            stream: ours,
            serial: 0,
            buffer: vec![0; MAX_FRAME],
        };
        let gone = AtomicBool::new(true);
        assert_eq!(bus.open(1000, &gone).unwrap(), None);
        drop(theirs);
    }
}
