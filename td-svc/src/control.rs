//! The control socket: `/run/td-svc/control`.
//!
//! One thread blocked in `accept`, handing each request to the main loop and
//! writing back what it answers. The main loop stays the sole owner of
//! supervision state (DESIGN.md §5), so nothing here touches a `Service` — a
//! request crosses as a message and the reply crosses back the same way.
//!
//! Connections are served ONE AT A TIME on that thread. Control traffic is an
//! operator typing, not a hot path, and serialising it means a slow client
//! cannot interleave with another mid-reply.
//!
//! An image that defines the observer group also gets the status socket,
//! `/run/td-svc-status/socket`, served the same way on a thread of its own,
//! which answers `status` and nothing else to that group's members
//! (DESIGN.md §8, "Observation").
//! A table with primary activation units also admits `activate NAME` for
//! the primary group on its own endpoint (DESIGN.md §8).

use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::mpsc::{SyncSender as Sender, TrySendError};
use std::sync::{Condvar, Mutex};
use std::time::Duration;
use td_alloc::{Budget, BudgetShared, BudgetString};

use crate::supervise::{log, Event};

pub const DIR: &str = "/run/td-svc";
pub const PATH: &str = "/run/td-svc/control";
pub const STATUS_DIR: &str = "/run/td-svc-status";
pub const STATUS_PATH: &str = "/run/td-svc-status/socket";
const ACTIVATE_DIR: &str = "/run/td-svc-activate";
pub const ACTIVATE_PATH: &str = "/run/td-svc-activate/socket";
// td-login's primary_account::parse requires uid = gid = 1000 for every name.
const PRIMARY_GROUP: u32 = 1000;
pub const ACTIVATED: &str = "activation requested\n";

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Endpoint {
    Control,
    Status,
    Activate,
}

/// The group whose members may read service status and logs. An image that
/// defines none gets neither.
pub const OBSERVER_GROUP: &str = "svc-log";
/// Traversable by this restricted endpoint's group.
const STATUS_DIR_MODE: u32 = 0o750;
/// connect(2) needs write permission on the socket inode, which `bind`
/// creates at `0777 & ~umask` as root's: the group needs it stated.
const STATUS_SOCKET_MODE: u32 = 0o660;
/// `O_DIRECTORY | O_NOFOLLOW`: a directory shared by descriptor is the one
/// checked, never what a link at its path names.
const O_DIRECTORY_NOFOLLOW: i32 = 0o200000 | 0o400000;
const MAX_GROUP_FILE: u64 = 1 << 20;

/// The directory is `0700` BEFORE the socket exists inside it.
///
/// A socket's own mode is not portably enforced — Linux does check it, but the
/// bind races: between `bind` and a `set_permissions` on the socket there is a
/// window where the default mode applies. Creating the *directory* restricted
/// first closes it, because a path that cannot be traversed cannot be connected
/// to whatever the socket's own bits say.
const DIR_MODE: u32 = 0o700;

/// How long a client waits for the main loop to answer.
///
/// Bounded rather than infinite so a wedged supervisor produces a diagnostic
/// instead of a hung shell — the operator reaching for this socket is often
/// doing so BECAUSE something is wrong, and a control tool that hangs then is
/// the least useful thing it could do.
const REPLY_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a client may take to send its request line.
///
/// Connections are served ONE AT A TIME, so a client that connects and never
/// sends a newline would otherwise block the accept thread for good — and the
/// control socket is most wanted exactly when something is already wrong.
const READ_TIMEOUT: Duration = Duration::from_secs(5);

/// How long the reply may take to go out. Same argument as `READ_TIMEOUT`: a
/// client that asks and then stops reading must not hold the accept thread.
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);

/// The longest reply a client will read. Bounded for the same reason the
/// request is: a client must not be a way to exhaust memory either.
const MAX_REPLY: usize = 1 << 20;

/// The longest request accepted. Every verb is a word and a service name; a
/// megabyte of it is not a request, and `read_line` on an unbounded stream is
/// an unbounded allocation inside PID 1's only supervisor.
pub const MAX_REQUEST: usize = 4096;

/// Remove a socket left by a supervisor that DIED — and only that.
///
/// td-svc is respawned by PID 1, so finding a socket here after a crash is the
/// ordinary case, and `bind` fails with EADDRINUSE on an existing path whether
/// or not anyone is listening; refusing to unlink would cost the socket until
/// the next reboot. But unlinking unconditionally is worse: `0700` keeps out
/// other USERS, not a second root td-svc, so a second instance would make the
/// first unreachable while both went on supervising, and every later `stop`
/// would address the wrong one.
///
/// Connecting is the test, because it is the same question a client asks. A
/// refused connection means nobody is accepting and the file is a corpse; a
/// successful one means a live supervisor owns this path and we must not.
fn clear_stale(path: &Path) -> std::io::Result<()> {
    // `symlink_metadata`, not `exists`: `exists` follows symlinks, so a
    // DANGLING one at this path reports absent, the unlink is skipped, and
    // `bind` then fails EADDRINUSE against a link pointing nowhere — no
    // control socket until the next reboot, for a file we could have removed.
    if path.symlink_metadata().is_err() {
        return Ok(());
    }
    // Only a refusal PROVES nobody is listening. Any other error — EACCES,
    // EMFILE, EINTR — says the question could not be asked, and unlinking on
    // one of those would take a LIVE supervisor's socket away because the
    // machine was briefly out of descriptors. Fail closed: keep the path.
    match UnixStream::connect(path) {
        Ok(_) => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AddrInUse,
                format!("{} is served by a live supervisor", path.display()),
            ))
        }
        // Both mean nobody is listening, and we only got here because
        // something IS at this path: a refusal is a dead socket, and ENOENT is
        // a symlink pointing nowhere. Returning early on the latter would skip
        // the unlink and leave `bind` failing against the link forever.
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound
            ) => {}
        Err(e) => {
            return Err(std::io::Error::other(format!(
                "{}: cannot tell whether a supervisor is listening ({e}); \
                 leaving it alone",
                path.display()
            )))
        }
    }
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// Create the directory AT its final mode, verify it, and bind.
///
/// `create_dir_all` would make it `0777 & ~umask`, and td-svc inherits PID 1's
/// umask, which PID 1 never sets — so the directory would exist world-writable
/// for the window before a `set_permissions` narrowed it. Anything that opened
/// a descriptor to it in that window keeps traversal rights afterwards, which
/// would put `stop`/`start` on this machine's services behind no barrier at
/// all. `mkdir(2)` applies the mode atomically and umask can only REMOVE bits
/// from it, so 0700 is a ceiling as well as a floor.
pub fn bind(dir: &str, path: &str) -> std::io::Result<UnixListener> {
    ensure_dir(dir)?;
    clear_stale(Path::new(path))?;
    UnixListener::bind(path)
}

/// The directory half of `bind`, shared with the eviction record.
///
/// Eviction writes into this directory BEFORE the socket is bound, so if it
/// created the directory itself with `create_dir_all` the 0700 reasoning above
/// would be defeated by the one caller that runs first.
pub fn ensure_dir(dir: &str) -> std::io::Result<()> {
    ensure_dir_for(dir, DIR_MODE, None)
}

/// `ensure_dir` at `mode`, and with `group` as its group when one is named.
/// A directory created here is the root group's until the `chown`, which no
/// other account belongs to.
fn ensure_dir_for(dir: &str, mode: u32, group: Option<u32>) -> std::io::Result<()> {
    match std::fs::DirBuilder::new().mode(mode).create(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            // Pre-existing: it was not created here, so its mode and owner are
            // not ours to assume. A directory somebody else owns is refused
            // rather than narrowed — narrowing does not revoke a descriptor
            // they already hold.
            let meta = std::fs::symlink_metadata(dir)?;
            if !meta.is_dir() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("{dir} exists and is not a directory"),
                ));
            }
            if meta.uid() != nix_getuid() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    format!("{dir} is owned by uid {}, not by this process", meta.uid()),
                ));
            }
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode))?;
        }
        Err(e) => return Err(e),
    }
    if let Some(gid) = group {
        share_dir(Path::new(dir), mode, gid)?;
    }
    Ok(())
}

/// Give a directory this process owns `gid` and `mode`, through a
/// descriptor opened without following a link.
pub(crate) fn share_dir(dir: &Path, mode: u32, gid: u32) -> std::io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let handle = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(O_DIRECTORY_NOFOLLOW)
        .open(dir)?;
    let meta = handle.metadata()?;
    if !meta.is_dir() || meta.uid() != nix_getuid() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("{} is not a directory this process owns", dir.display()),
        ));
    }
    std::os::unix::fs::fchown(&handle, None, Some(gid))?;
    handle.set_permissions(std::fs::Permissions::from_mode(mode))
}

/// Never parse a prefix of an input whose storage was refused.
pub(crate) fn read_text<'a>(
    mut reader: impl Read,
    buf: &'a mut Vec<u8>,
    admission: &td_alloc::Alloc,
) -> std::io::Result<&'a str> {
    let mut chunk = [0; 8192];
    buf.clear();
    loop {
        let n = match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        let bytes = chunk.get(..n).ok_or(std::io::ErrorKind::InvalidData)?;
        // Keep geometric growth and copy the whole chunk at once.
        let start = buf.len();
        let end = start
            .checked_add(n)
            .ok_or(std::io::ErrorKind::OutOfMemory)?;
        td_alloc::reserve_vec(admission, buf, n)
            .and_then(|()| td_alloc::resize_in(admission, buf, end, 0))
            .map_err(|_| std::io::ErrorKind::OutOfMemory)?;
        buf.get_mut(start..end)
            .ok_or(std::io::ErrorKind::InvalidData)?
            .copy_from_slice(bytes);
    }
    std::str::from_utf8(buf).map_err(|_| std::io::ErrorKind::InvalidData.into())
}

/// The gid of `OBSERVER_GROUP` in `/etc/group`, if the image defines one
/// other than root's.
pub fn observer_group() -> Option<u32> {
    let admission = td_alloc::Alloc::UNLIMITED;
    let file = std::fs::File::open("/etc/group").ok()?.take(MAX_GROUP_FILE);
    group_gid(
        read_text(file, &mut Vec::new(), &admission).ok()?,
        OBSERVER_GROUP,
    )
}

fn group_gid(text: &str, name: &str) -> Option<u32> {
    text.lines().find_map(|line| {
        let mut fields = line.split(':');
        if fields.next()? != name {
            return None;
        }
        fields.nth(1)?.parse().ok().filter(|gid| *gid != 0)
    })
}

/// Whether the status socket answers `request`: `status`, or `status NAME`.
fn status_only(request: &str) -> bool {
    let mut words = request.split_whitespace();
    words.next() == Some("status") && words.nth(1).is_none()
}

/// Is this directory a place a root process may take instructions from?
///
/// The eviction record names pids that td-svc will signal as root, so a
/// directory anyone else can WRITE is a way to choose them. `ensure_dir`
/// establishes this for a directory td-svc created; a reader that runs before
/// the socket is bound has to establish it for itself.
///
/// Write bits only, not `DIR_MODE`: a root-owned 0755 `/run/td-svc` that some
/// earlier boot step made is still a directory only root can put a record in,
/// and refusing it would disable eviction on a machine that is not under
/// attack. Being readable is not the threat here — the socket, where traversal
/// is what grants `stop`, is the stricter case and keeps 0700.
pub fn dir_is_trusted(dir: &str) -> bool {
    std::fs::symlink_metadata(dir).is_ok_and(|meta| {
        meta.is_dir() && meta.uid() == nix_getuid() && meta.permissions().mode() & 0o022 == 0
    })
}

/// This process's effective uid, without `libc`. `/proc/self/status` carries
/// it, and td-svc already depends on `/proc` for everything else it knows
/// about processes (I3).
pub(crate) fn nix_getuid() -> u32 {
    let mut buf = Vec::new();
    let admission = td_alloc::Alloc::UNLIMITED;
    let Ok(status) = std::fs::File::open("/proc/self/status")
        .and_then(|file| read_text(file, &mut buf, &admission))
    else {
        // Unreadable /proc: assume nothing matches, so a pre-existing directory
        // is refused rather than adopted.
        return u32::MAX;
    };
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("Uid:") {
            if let Some(effective) = rest.split_whitespace().nth(1) {
                return effective.parse().unwrap_or(u32::MAX);
            }
        }
    }
    u32::MAX
}

fn activation_only(request: &str) -> bool {
    use td_svc_model::values::{name_syntax, MAX_LEAF_NAME};
    request.strip_prefix("activate ").is_some_and(|name| {
        name_syntax(name) && name.len() <= MAX_LEAF_NAME && !name.starts_with('-')
    })
}

const ACK_SPACE: usize = MAX_REQUEST + 256;
pub const UNAVAILABLE: &str = "error: control storage unavailable\n";
const TIMEOUT: &str = "error: supervisor did not answer in time\n";
const BUSY: &str = "error: supervisor event queue full; retry the request\n";
// Room for the request and reply slot, and the old and replacement
// layouts of a reply growing to the protocol limit.
pub const STORAGE: usize = 3 * MAX_REPLY + 2 * MAX_REQUEST;
pub type Reply = Result<BudgetString, &'static str>;

/// Reserve space for a successful action before it can change state.
/// Each acknowledgement is a name from the request and under 256
/// bytes of fixed wording and numbers. Reload prepares its reply first.
struct Output {
    text: BudgetString,
    too_long: bool,
}

impl std::fmt::Write for Output {
    fn write_str(&mut self, text: &str) -> std::fmt::Result {
        if text.len() > MAX_REPLY.saturating_sub(self.text.len()) {
            self.too_long = true;
            return Err(std::fmt::Error);
        }
        self.text.try_push_str(text).map_err(|_| std::fmt::Error)
    }
}

pub fn answer(runtime: &mut crate::supervise::Runtime, request: &str, budget: &Budget) -> Reply {
    let mut out = Output {
        text: td_alloc::BudgetString::with_capacity(budget, ACK_SPACE).map_err(|_| UNAVAILABLE)?,
        too_long: false,
    };
    match runtime.control_into(request, &mut out) {
        Ok(()) => Ok(out.text),
        Err(_) if out.too_long => {
            Err("error: reply exceeds 1 MiB; for status ask for a single unit\n")
        }
        Err(_) => Err(UNAVAILABLE),
    }
}

/// A request owns one slot until both the listener and the loop let go.
/// A late reply cannot become the next client's answer.
#[derive(Default)]
struct Slot {
    result: Mutex<Option<Reply>>,
    ready: Condvar,
}

impl Slot {
    fn wait(&self) -> Reply {
        let result = self
            .result
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (mut result, _) = self
            .ready
            .wait_timeout_while(result, REPLY_TIMEOUT, |r| r.is_none())
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        result.take().unwrap_or(Err(TIMEOUT))
    }
}

pub struct Responder {
    slot: BudgetShared<Slot>,
    sent: bool,
}

impl Responder {
    pub fn budget(&self) -> &Budget {
        self.slot.budget()
    }

    fn deliver(&self, reply: Reply) {
        let mut result = self
            .slot
            .result
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *result = Some(reply);
        self.slot.ready.notify_one();
    }

    pub fn send(mut self, reply: Reply) {
        self.deliver(reply);
        self.sent = true;
    }
}

impl Drop for Responder {
    fn drop(&mut self) {
        if !self.sent {
            self.deliver(Err(TIMEOUT));
        }
    }
}

fn submit(tx: &Sender<Event>, request: &str, budget: &Budget) -> Reply {
    let request = BudgetString::copy(budget, request).map_err(|_| UNAVAILABLE)?;
    let slot = BudgetShared::new(budget, Slot::default()).map_err(|_| UNAVAILABLE)?;
    let reply = Responder {
        slot: slot.try_clone().map_err(|_| UNAVAILABLE)?,
        sent: false,
    };
    match tx.try_send(Event::Control { request, reply }) {
        Ok(()) => slot.wait(),
        Err(TrySendError::Disconnected(_)) => Err("error: supervisor is not accepting requests\n"),
        Err(TrySendError::Full(_)) => Err(BUSY),
    }
}

fn read_request<'a>(
    stream: &mut impl Read,
    buf: &'a mut [u8],
) -> Result<Option<&'a str>, &'static str> {
    const READ: &str = "error: could not read the request\n";
    const INCOMPLETE: &str = "error: request too long or incomplete\n";
    let mut used = 0;
    while let Some(tail) = buf.get_mut(used..).filter(|tail| !tail.is_empty()) {
        let count = match stream.read(tail) {
            Ok(0) if used == 0 => return Ok(None),
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return Err(READ),
        };
        let bytes = tail.get(..count).ok_or(READ)?;
        if let Some(end) = bytes.iter().position(|&b| b == b'\n') {
            let line = std::str::from_utf8(buf.get(..used + end).ok_or(READ)?).map_err(|_| READ)?;
            return Ok(Some(line.trim()));
        }
        used += count;
    }
    Err(INCOMPLETE)
}

/// Read a line, enforce this endpoint's allowlist, ask the loop, reply.
pub(crate) fn serve(stream: UnixStream, tx: &Sender<Event>, endpoint: Endpoint) {
    serve_in(stream, tx, endpoint, Budget::new(STORAGE));
}

fn serve_in(
    mut stream: UnixStream,
    tx: &Sender<Event>,
    endpoint: Endpoint,
    budget: Result<Budget, td_alloc::BudgetError>,
) {
    let quiet = endpoint != Endpoint::Control;
    if let Err(e) = stream.set_read_timeout(Some(READ_TIMEOUT)) {
        if !quiet {
            crate::logs::log_fmt(format_args!("control: cannot bound a client read: {e}"));
        }
        return;
    }
    let mut line = [0; MAX_REQUEST];
    let request = match read_request(&mut stream, &mut line) {
        Ok(Some(request)) => request,
        Ok(None) => return,
        Err(why) => {
            respond(stream, why, quiet);
            return;
        }
    };
    if endpoint == Endpoint::Activate && !activation_only(request) {
        respond(stream, "error: expected activate NAME\n", quiet);
        return;
    }
    if endpoint == Endpoint::Status && !status_only(request) {
        respond(stream, "error: this socket answers status only\n", quiet);
        return;
    }
    let Ok(budget) = budget else {
        respond(stream, UNAVAILABLE, quiet);
        return;
    };
    let power = !quiet && matches!(request, "reboot" | "poweroff" | "halt");
    if power {
        crate::logs::record(format_args!("control: received {request}"));
    }
    let result = submit(tx, request, &budget);
    let reply = result.as_deref().unwrap_or_else(|reason| reason);
    if !quiet && reply == TIMEOUT {
        log("control: supervisor did not answer in time");
    } else if power && reply != UNAVAILABLE {
        crate::logs::record(format_args!("control: {}", reply.trim_end()));
    }
    respond(stream, reply, quiet);
}

fn respond(mut stream: UnixStream, reply: &str, quiet: bool) {
    // The last unbounded wait on the accept thread. A client that sends a
    // request and then never reads blocks `write_all` once the reply outgrows
    // the socket buffer, and connections are served one at a time — so this is
    // the same argument as READ_TIMEOUT, at the other end of the exchange.
    if let Err(e) = stream.set_write_timeout(Some(WRITE_TIMEOUT)) {
        if !quiet {
            crate::logs::log_fmt(format_args!("control: cannot bound a client write: {e}"));
        }
        return;
    }
    if let Err(e) = stream.write_all(reply.as_bytes()) {
        if !quiet {
            crate::logs::log_fmt(format_args!("control: writing a reply: {e}"));
        }
    }
}

/// The client owns its reply until it has written it out.
#[derive(Debug)]
pub enum ClientError {
    Connect(&'static str, std::io::Error),
    Io(std::io::Error),
    Refused(&'static str),
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Connect(path, e) => write!(f, "{path}: {e}; is td-svc running?"),
            Self::Io(e) => write!(f, "control socket: {e}"),
            Self::Refused(why) => f.write_str(why),
        }
    }
}

pub fn request_line<'a>(words: &[String], buf: &'a mut [u8]) -> Option<&'a str> {
    let mut rest = &mut *buf;
    for (i, word) in words.iter().enumerate() {
        if i != 0 {
            rest.write_all(b" ").ok()?;
        }
        rest.write_all(word.as_bytes()).ok()?;
    }
    // Leave room for the terminating newline in the wire limit.
    let spare = rest.len();
    if spare == 0 {
        return None;
    }
    std::str::from_utf8(buf.get(..buf.len() - spare)?).ok()
}

/// Use only the primary endpoint for activation. Other requests ask
/// the control socket, or, for a `status` the caller
/// may not ask there, the status socket, so an observer types the same
/// `td-svc status`. A failed connect names the supervisor, since the
/// overwhelmingly likely cause is that none is running, and an operator
/// reading a bare ENOENT would go looking for a missing file.
pub fn ask_any<'a>(
    request: &str,
    reply: &'a mut td_alloc::BudgetVec<u8>,
) -> Result<&'a str, ClientError> {
    let path = if request.split_whitespace().next() == Some("activate") {
        ACTIVATE_PATH
    } else {
        PATH
    };
    match UnixStream::connect(path) {
        Ok(stream) => exchange(stream, request, reply),
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied && status_only(request) => {
            // One who is no observer either is told about the control socket.
            match UnixStream::connect(STATUS_PATH) {
                Ok(stream) => exchange(stream, request, reply),
                Err(status)
                    if matches!(
                        status.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
                    ) =>
                {
                    Err(ClientError::Connect(PATH, e))
                }
                Err(status) => Err(ClientError::Connect(STATUS_PATH, status)),
            }
        }
        Err(e) => Err(ClientError::Connect(path, e)),
    }
}

#[cfg(test)]
pub(crate) use tests::ask;

/// Only reload can acknowledge a state change with a list of units.
fn receive_capacity(request: &str) -> usize {
    if request.split_whitespace().next() == Some("reload") {
        MAX_REPLY
    } else {
        ACK_SPACE
    }
}

pub fn receive_buffer(
    budget: &Budget,
    request: &str,
) -> Result<td_alloc::BudgetVec<u8>, td_alloc::BudgetError> {
    td_alloc::BudgetVec::with_capacity(budget, receive_capacity(request))
}

/// Send one request, read the whole reply.
///
/// Shutting down the write half is what ends the request — the server reads a
/// LINE, so a client that holds the connection open would be answered anyway,
/// but half-closing means the read below cannot block on a peer that has
/// nothing more to say.
fn exchange<'a>(
    mut stream: UnixStream,
    request: &str,
    reply: &'a mut td_alloc::BudgetVec<u8>,
) -> Result<&'a str, ClientError> {
    use ClientError::{Io, Refused};
    reply.clear();
    // Admit the receive buffer before issuing a command that may take effect.
    if reply.capacity() < receive_capacity(request) {
        return Err(Refused("control storage unavailable"));
    }
    stream.write_all(request.as_bytes()).map_err(Io)?;
    stream.write_all(b"\n").map_err(Io)?;
    stream.shutdown(std::net::Shutdown::Write).map_err(Io)?;
    stream.set_read_timeout(Some(REPLY_TIMEOUT)).map_err(Io)?;
    let mut buf = [0; 8192];
    loop {
        let n = match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(Io(e)),
        };
        if n > MAX_REPLY.saturating_sub(reply.len()) {
            return Err(Refused("control reply exceeds 1 MiB"));
        }
        let bytes = buf.get(..n).ok_or(Refused("invalid control read"))?;
        reply
            .try_extend_from_slice(bytes)
            .map_err(|_| Refused("control storage unavailable"))?;
    }
    if reply.is_empty() {
        return Err(Refused("supervisor closed without answering"));
    }
    std::str::from_utf8(reply).map_err(|_| Refused("invalid UTF-8 in control reply"))
}

/// Accept and serve until the listener dies. Split from `spawn` so a test can
/// drive the real loop on a scratch socket — the shipped path is under `/run`,
/// which only root can create in, so a `spawn` that binds it internally is a
/// loop nothing can exercise.
fn serve_forever(listener: UnixListener, tx: &Sender<Event>, endpoint: Endpoint) {
    for stream in listener.incoming() {
        match stream {
            Ok(stream) => serve(stream, tx, endpoint),
            // One refused connection is not a reason to stop accepting.
            Err(e) => crate::logs::log_fmt(format_args!("control: accept: {e}")),
        }
    }
}

/// Start the accept loop. Failure to bind is reported and NOT fatal: a
/// supervisor with no control socket still supervises, and the console is worth
/// more than the socket.
pub fn spawn(tx: Sender<Event>) {
    start(
        bind(DIR, PATH),
        PATH,
        "td-svc-control",
        tx,
        Endpoint::Control,
    );
}

/// Start the status socket for `group`'s members, with the same bounds.
pub fn spawn_status(tx: Sender<Event>, group: u32) {
    start(
        bind_group(STATUS_DIR, STATUS_PATH, group),
        STATUS_PATH,
        "td-svc-status",
        tx,
        Endpoint::Status,
    );
}

pub fn spawn_activation(tx: Sender<Event>) {
    start(
        bind_group(ACTIVATE_DIR, ACTIVATE_PATH, PRIMARY_GROUP),
        ACTIVATE_PATH,
        "td-svc-activate",
        tx,
        Endpoint::Activate,
    );
}

/// A restricted socket's directory, then the socket, each given `group`.
/// Until the socket's own `chown` it is root's, which no observer is.
fn bind_group(dir: &str, path: &str, group: u32) -> std::io::Result<UnixListener> {
    ensure_dir_for(dir, STATUS_DIR_MODE, Some(group))?;
    clear_stale(Path::new(path))?;
    let listener = UnixListener::bind(path)?;
    std::os::unix::fs::lchown(path, None, Some(group))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(STATUS_SOCKET_MODE))?;
    Ok(listener)
}

fn start(
    listener: std::io::Result<UnixListener>,
    path: &str,
    thread: &str,
    tx: Sender<Event>,
    endpoint: Endpoint,
) {
    let listener = match listener {
        Ok(listener) => listener,
        Err(e) => {
            log(&format!("control: {path}: {e}; running without it"));
            return;
        }
    };
    // `std::thread::spawn` PANICS when the thread cannot be created, and the
    // release profile is `panic=abort` — so a resource limit would take the
    // supervisor down rather than cost it a socket.
    if std::thread::Builder::new()
        .name(thread.into())
        .spawn(move || serve_forever(listener, &tx, endpoint))
        .is_err()
    {
        log(&format!(
            "control: cannot start the accept thread; running without {path}"
        ));
    }
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::indexing_slicing,
        clippy::unreachable,
        clippy::panic
    )]
    use super::*;
    use std::io::{BufRead, BufReader};

    /// One request to the socket at `path`, for the tests here and in main.rs.
    pub(crate) fn ask(path: &str, request: &str) -> Result<String, String> {
        let stream =
            UnixStream::connect(path).map_err(|e| format!("{path}: {e}; is td-svc running?"))?;
        let budget = Budget::new(STORAGE).map_err(|e| e.to_string())?;
        let mut reply = receive_buffer(&budget, request).map_err(|e| e.to_string())?;
        exchange(stream, request, &mut reply)
            .map(str::to_owned)
            .map_err(|e| e.to_string())
    }

    fn channel<T>() -> (Sender<T>, std::sync::mpsc::Receiver<T>) {
        std::sync::mpsc::sync_channel(1)
    }

    fn answer_test(reply: Responder, text: &str) {
        let text = BudgetString::copy(reply.budget(), text).unwrap();
        reply.send(Ok(text));
    }

    #[test]
    fn the_observer_group_is_read_by_name_and_never_root() {
        let group = "root:x:0:\nwheel:x:10:ada\nsvc-log:x:994:ada\n";
        assert_eq!(group_gid(group, "svc-log"), Some(994));
        assert_eq!(group_gid(group, "svc"), None);
        assert_eq!(group_gid("svc-log:x:0:\n", "svc-log"), None);
        assert_eq!(group_gid("svc-log:x:no:\n", "svc-log"), None);
        assert_eq!(group_gid("svc-log\n", "svc-log"), None);
    }

    #[test]
    fn the_status_socket_answers_status_alone() {
        for request in ["status", "status sshd", " status  sshd "] {
            assert!(status_only(request), "{request}");
        }
        for request in [
            "",
            "stop sshd",
            "statusx",
            "status a b",
            "reboot",
            "start status",
        ] {
            assert!(!status_only(request), "{request}");
        }
    }

    #[test]
    fn activation_socket_admits_one_literal_unit_and_no_other_verbs() {
        let root = td_fs::TempDir::new("svc-activate").unwrap();
        let dir = root.path().join("activate");
        let socket = dir.join("socket");
        let path = socket.to_str().unwrap();
        let listener = bind_group(dir.to_str().unwrap(), path, own_gid()).unwrap();
        let refused = [
            "start worker",
            "stop worker",
            "status",
            "poweroff",
            "activate",
            "activate worker another",
            "activate /bin/worker",
            "activate -x",
            "activate ..",
            "activate w\0",
            "activate  worker",
            "activate\tworker",
            "activate worker; reboot",
        ];
        let (tx, rx) = channel();
        std::thread::scope(|scope| {
            let server = scope.spawn(move || {
                for _ in 0..=refused.len() {
                    let (stream, _) = listener.accept().unwrap();
                    serve(stream, &tx, Endpoint::Activate);
                }
            });
            for request in refused {
                assert!(
                    ask(path, request).unwrap().starts_with("error:"),
                    "{request}"
                );
            }
            let client = scope.spawn(|| ask(path, "activate test_worker-1"));
            let Event::Control { request, reply } =
                rx.recv_timeout(Duration::from_secs(5)).unwrap()
            else {
                panic!("expected a control request")
            };
            assert_eq!(request, "activate test_worker-1");
            answer_test(reply, ACTIVATED);
            assert_eq!(client.join().unwrap().unwrap(), ACTIVATED);
            server.join().unwrap();
        });
        assert!(rx.try_recv().is_err());
    }

    /// Over a real socket: `status` crosses to the loop, `stop` never does.
    #[test]
    fn the_status_socket_refuses_every_other_verb_before_the_loop() {
        let dir = td_fs::TempDir::new("td-svc-status").unwrap();
        let path = dir.path().join("socket");
        let listener = UnixListener::bind(&path).unwrap();
        let (tx, rx) = channel();
        std::thread::spawn(move || serve_forever(listener, &tx, Endpoint::Status));
        let socket = path.to_str().unwrap().to_owned();
        let asker = {
            let socket = socket.clone();
            std::thread::spawn(move || ask(&socket, "status sshd").unwrap())
        };
        match rx.recv_timeout(Duration::from_secs(10)).unwrap() {
            Event::Control { request, reply } => {
                assert_eq!(request, "status sshd");
                answer_test(reply, "sshd running pid=1 failures=0\n");
            }
            _ => unreachable!("the status request did not reach the loop"),
        }
        assert_eq!(asker.join().unwrap(), "sshd running pid=1 failures=0\n");
        assert_eq!(
            ask(&socket, "stop sshd").unwrap(),
            "error: this socket answers status only\n"
        );
        assert!(rx.recv_timeout(Duration::from_millis(200)).is_err());
    }

    #[test]
    fn the_status_socket_and_its_directory_are_the_groups() {
        let root = td_fs::TempDir::new("td-svc-status-bind").unwrap();
        let dir = root.path().join("status");
        let path = dir.join("socket");
        let gid = own_gid();
        let _listener = bind_group(dir.to_str().unwrap(), path.to_str().unwrap(), gid).unwrap();
        let socket = std::fs::symlink_metadata(&path).unwrap();
        assert_eq!((socket.mode() & 0o7777, socket.gid()), (0o660, gid));
        let dir = std::fs::metadata(&dir).unwrap();
        assert_eq!((dir.mode() & 0o7777, dir.gid()), (0o750, gid));
    }

    #[test]
    fn a_directory_is_shared_only_through_a_descriptor_it_owns() {
        let root = td_fs::TempDir::new("td-svc-share-link").unwrap();
        let target = root.path().join("target");
        std::fs::create_dir(&target).unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o700)).unwrap();
        let link = root.path().join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(share_dir(&link, 0o750, own_gid()).is_err());
        assert_eq!(std::fs::metadata(&target).unwrap().mode() & 0o7777, 0o700);
    }

    #[test]
    fn a_shared_directory_takes_its_group_and_mode() {
        let dir = td_fs::TempDir::new("td-svc-status-dir").unwrap();
        let shared = dir.path().join("status");
        let shared = shared.to_str().unwrap();
        let gid = own_gid();
        ensure_dir_for(shared, STATUS_DIR_MODE, Some(gid)).unwrap();
        let meta = std::fs::metadata(shared).unwrap();
        assert_eq!((meta.mode() & 0o7777, meta.gid()), (0o750, gid));
        // An existing one at another mode is brought to it.
        std::fs::set_permissions(shared, std::fs::Permissions::from_mode(0o700)).unwrap();
        ensure_dir_for(shared, STATUS_DIR_MODE, Some(gid)).unwrap();
        assert_eq!(std::fs::metadata(shared).unwrap().mode() & 0o7777, 0o750);
    }

    fn own_gid() -> u32 {
        let status = std::fs::read_to_string("/proc/self/status").unwrap();
        let line = status.lines().find(|l| l.starts_with("Gid:")).unwrap();
        line.split_whitespace().nth(2).unwrap().parse().unwrap()
    }

    fn scratch(name: &str) -> (String, String) {
        let dir = format!(
            "{}/td-svc-control-{}-{}",
            std::env::temp_dir().display(),
            std::process::id(),
            name
        );
        let path = format!("{dir}/control");
        let _ = std::fs::remove_dir_all(&dir);
        (dir, path)
    }

    /// A socket left behind by a supervisor that DIED must not stop the next
    /// one binding. PID 1 respawns td-svc, so this is the ordinary case after a
    /// crash — refusing here would cost the socket until the next reboot.
    ///
    /// Dropping the listener is what a dead supervisor leaves: the fd closes,
    /// the filesystem entry stays. An earlier version of this test used
    /// `mem::forget`, which keeps the listener OPEN — so it was asserting that
    /// a LIVE supervisor's socket gets stolen, the exact bug below.
    #[test]
    fn a_stale_socket_from_a_dead_supervisor_is_replaced() {
        let (dir, path) = scratch("stale");
        let first = bind(&dir, &path).unwrap();
        drop(first);
        assert!(
            Path::new(&path).exists(),
            "dropping a listener should leave the path behind; the test premise is gone"
        );
        let second = bind(&dir, &path);
        assert!(
            second.is_ok(),
            "rebinding over a dead supervisor's socket failed: {:?}",
            second.err()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// ...and a socket a LIVE supervisor is serving must NOT be taken.
    ///
    /// `0700` keeps out other users, not a second root td-svc. Unlinking
    /// unconditionally would make the first supervisor unreachable while both
    /// went on supervising, so every later `stop` would address the wrong one —
    /// and nothing would say so.
    #[test]
    fn a_live_supervisors_socket_is_not_stolen() {
        let (dir, path) = scratch("live");
        let live = bind(&dir, &path).unwrap();
        // Someone is accepting on it, exactly as a running supervisor is.
        let second = bind(&dir, &path);
        assert!(
            second.is_err(),
            "a second supervisor took a live socket out from under the first"
        );
        let e = second.err().map(|e| e.to_string()).unwrap_or_default();
        assert!(
            e.contains("live supervisor"),
            "the refusal must say why, got {e:?}"
        );
        drop(live);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The directory must be private from the instant it exists, not from
    /// shortly after. `create_dir_all` uses `0777 & ~umask`, and td-svc
    /// inherits PID 1's umask, which PID 1 never sets — so a
    /// create-then-narrow leaves a window in which anything can open a
    /// descriptor to it and keep traversal rights forever after.
    #[test]
    fn the_directory_is_never_briefly_world_accessible() {
        let (dir, path) = scratch("atomic");
        // Prove the mode is applied by mkdir(2) itself under a permissive
        // umask, which is the condition the boot actually runs under.
        let listener = bind(&dir, &path).unwrap();
        let mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode, DIR_MODE,
            "the control directory is {mode:o}, not {DIR_MODE:o}"
        );
        drop(listener);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A client that connects and never finishes its request must not hold the
    /// accept thread, which serves connections one at a time. The bound is on
    /// the READ, so it applies before any request exists to answer.
    #[test]
    fn an_incomplete_request_is_refused_rather_than_held() {
        let (dir, path) = scratch("partial");
        let listener = bind(&dir, &path).unwrap();
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            if let Some(Ok(stream)) = listener.incoming().next() {
                serve(stream, &tx, Endpoint::Control);
            }
        });

        let mut client = UnixStream::connect(&path).unwrap();
        // No newline, then half-close: a truncated request, not a request.
        client.write_all(b"stat").unwrap();
        client.shutdown(std::net::Shutdown::Write).unwrap();
        let mut got = String::new();
        BufReader::new(client).read_line(&mut got).unwrap();
        assert!(
            got.starts_with("error:"),
            "a truncated request was answered {got:?}; truncating it into a request \
             could run a different verb than the client sent"
        );
        // ...and nothing reached the loop, so no verb ran.
        assert!(
            rx.try_recv().is_err(),
            "a truncated request reached the loop"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A DANGLING symlink at the socket path must not block the socket.
    ///
    /// `path.exists()` follows symlinks, so a link pointing nowhere reported
    /// "absent", the unlink was skipped, and `bind` then failed against it —
    /// no control socket until the next reboot, for a file that could simply
    /// have been removed. Connecting through such a link reports ENOENT rather
    /// than a refusal, so treating only a refusal as proof of a corpse leaves
    /// exactly the same hole; both arms are needed and this reds without either.
    #[test]
    fn a_dangling_symlink_at_the_socket_path_is_cleared() {
        let (dir, path) = scratch("dangling");
        std::fs::DirBuilder::new()
            .mode(DIR_MODE)
            .recursive(true)
            .create(&dir)
            .unwrap();
        if std::os::unix::fs::symlink(format!("{dir}/nothing-here"), &path).is_err() {
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }
        let listener = bind(&dir, &path);
        assert!(
            listener.is_ok(),
            "a dangling symlink kept the control socket from binding: {:?}",
            listener.err()
        );
        drop(listener);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A client that connects and says NOTHING must be released, not held.
    ///
    /// This is the case `READ_TIMEOUT` exists for, and the one the truncated-
    /// request test does not reach: half-closing ends `read_line` at EOF, so
    /// the timeout never runs. Connections are served one at a time, so a
    /// silent client that is never released takes the control socket with it —
    /// and it is wanted most when something is already wrong. Deleting
    /// `set_read_timeout` outright left the suite green before this.
    #[test]
    fn a_client_that_sends_nothing_does_not_hold_the_accept_thread() {
        let (dir, path) = scratch("silent");
        let listener = bind(&dir, &path).unwrap();
        let (tx, _rx) = channel();
        let (done_tx, done_rx) = channel();
        std::thread::spawn(move || {
            if let Some(Ok(stream)) = listener.incoming().next() {
                serve(stream, &tx, Endpoint::Control);
            }
            let _ = done_tx.send(());
        });

        // Connect, then hold the connection open and send nothing at all.
        let client = UnixStream::connect(&path).unwrap();
        let released = done_rx.recv_timeout(READ_TIMEOUT.saturating_mul(3)).is_ok();
        drop(client);
        assert!(
            released,
            "serve never returned for a silent client, so one connection that \
             sends nothing takes the whole control socket down"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The request cap binds, and binds without a newline ever arriving.
    ///
    /// `read_line` on an unbounded stream is an unbounded allocation inside
    /// PID 1's only supervisor. Raising `MAX_REQUEST` to `u64::MAX` left the
    /// suite green before this: the truncated-request test half-closes after
    /// four bytes, so nothing ever reached the cap.
    #[test]
    fn a_request_past_the_cap_is_refused() {
        let (dir, path) = scratch("toolong");
        let listener = bind(&dir, &path).unwrap();
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            if let Some(Ok(stream)) = listener.incoming().next() {
                serve(stream, &tx, Endpoint::Control);
            }
        });

        let mut client = UnixStream::connect(&path).unwrap();
        // Well past the cap, and no newline anywhere in it.
        let flood = vec![b'x'; MAX_REQUEST * 2];
        // The peer stops reading at the cap, so a short write is the expected
        // outcome rather than a failure of the test.
        let _ = client.write_all(&flood);
        let mut got = String::new();
        let _ = BufReader::new(client).read_line(&mut got);
        assert!(
            got.starts_with("error:"),
            "a request past the cap was answered {got:?} instead of refused"
        );
        assert!(
            rx.try_recv().is_err(),
            "an over-long request reached the loop"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `bind` refuses a path that is not a directory it owns.
    ///
    /// `0700` keeps out other users, not another root process, so the checks
    /// on a PRE-EXISTING path are the whole barrier — and replacing the owner
    /// check with `if false` left the suite green before this.
    #[test]
    fn bind_refuses_a_directory_it_did_not_make() {
        let (dir, path) = scratch("notadir");
        // A plain file where the directory belongs. `create` reports
        // AlreadyExists for it, so this is exactly the branch that then has to
        // decide whether to adopt what it found.
        std::fs::write(&dir, b"not a directory").unwrap();
        let err = bind(&dir, &path).unwrap_err();
        assert_eq!(
            err.kind(),
            std::io::ErrorKind::InvalidInput,
            "bind adopted a non-directory at its socket path: {err}"
        );
        let _ = std::fs::remove_file(&dir);
    }

    #[test]
    fn the_reply_limit_is_exact_on_both_ends() {
        use std::fmt::Write as _;
        let budget = Budget::new(STORAGE).unwrap();
        let chunk = "a".repeat(8192);
        let mut out = Output {
            text: BudgetString::with_capacity(&budget, ACK_SPACE).unwrap(),
            too_long: false,
        };
        for _ in 0..MAX_REPLY / chunk.len() {
            out.write_str(&chunk).unwrap();
        }
        assert_eq!(out.text.len(), MAX_REPLY);
        assert!(!out.too_long);
        assert!(out.write_str("x").is_err());
        assert!(out.too_long);
        assert_eq!(out.text.len(), MAX_REPLY);
        drop(out);
        assert_eq!(budget.used(), Budget::metadata_bytes());

        let mut bytes = receive_buffer(&budget, "status").unwrap();
        for extra in [true, false] {
            let (client, mut server) = UnixStream::pair().unwrap();
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    let mut line = [0; MAX_REQUEST];
                    assert_eq!(
                        read_request(&mut server, &mut line).unwrap(),
                        Some("status")
                    );
                    for _ in 0..MAX_REPLY / chunk.len() {
                        server.write_all(chunk.as_bytes()).unwrap();
                    }
                    if extra {
                        server.write_all(b"x").unwrap();
                    }
                    server.shutdown(std::net::Shutdown::Write).unwrap();
                });
                let result = exchange(client, "status", &mut bytes);
                if extra {
                    assert!(matches!(
                        result,
                        Err(ClientError::Refused("control reply exceeds 1 MiB"))
                    ));
                } else {
                    assert_eq!(result.unwrap().len(), MAX_REPLY);
                }
            });
        }
    }

    #[test]
    fn a_partial_status_is_discarded_and_the_next_request_gets_every_line() {
        let table = (0..192)
            .map(|n| format!("[worker{n}]\ntype=oneshot\nexec=/bin/true\n"))
            .collect::<String>();
        let (units, problems) = crate::table::parse(&table);
        assert!(problems.is_empty());
        let (mut runtime, _) = crate::supervise::Runtime::new(units, "/unused");
        let short = Budget::with_reservation_limit(STORAGE, 1).unwrap();
        assert_eq!(
            answer(&mut runtime, "status", &short).unwrap_err(),
            UNAVAILABLE
        );
        assert_eq!(short.used(), Budget::metadata_bytes());
        let all = answer(&mut runtime, "status", &Budget::new(STORAGE).unwrap()).unwrap();
        assert_eq!(all.lines().count(), 192);
        assert!(all.starts_with("worker0 down pid=- failures=0\n"));
        assert!(all.ends_with("worker191 down pid=- failures=0\n"));
    }

    #[test]
    fn a_large_boot_table_cannot_inflate_the_event_queue() {
        let table = (0..384)
            .map(|n| format!("[worker{n}]\ntype=oneshot\nexec=/bin/true\n"))
            .collect::<String>();
        let (units, problems) = crate::table::parse(&table);
        assert!(problems.is_empty());
        let (mut runtime, complaints) = crate::supervise::Runtime::new(units, "/unused");
        assert!(complaints.is_empty());
        let tx = runtime.events();
        let exit = |generation| Event::Exited {
            generation,
            name: "worker0".into(),
            code: Some(0),
        };
        for generation in 0..1024 {
            tx.try_send(exit(generation)).unwrap();
        }
        let Err(std::sync::mpsc::TrySendError::Full(pending)) = tx.try_send(exit(1024)) else {
            panic!("table grew the event queue past 1024 entries");
        };
        let budget = Budget::new(STORAGE).unwrap();
        assert_eq!(submit(&tx, "stop worker0", &budget).unwrap_err(), BUSY);
        assert_eq!(budget.used(), Budget::metadata_bytes());
        let timeout = Duration::from_secs(5);
        std::thread::scope(|scope| {
            let waiter = scope.spawn(|| tx.send(pending));
            for expected in 0..=1024 {
                assert!(matches!(runtime.next_event(timeout),
                    Some(Event::Exited { generation, .. }) if generation==expected));
            }
            waiter.join().unwrap().unwrap();
            let client = scope.spawn(|| submit(&tx, "status", &budget));
            let event = runtime.next_event(timeout).unwrap();
            runtime.dispatch(event);
            let all = client.join().unwrap().unwrap();
            assert_eq!(all.lines().count(), 384);
            assert!(all.starts_with("worker0 down pid=- failures=0\n"));
        });
        assert_eq!(budget.used(), Budget::metadata_bytes());
    }

    #[test]
    fn a_full_event_queue_refuses_control_without_displacing_an_exit() {
        let (tx, rx) = channel();
        let budget = Budget::new(STORAGE).unwrap();
        tx.try_send(Event::Exited {
            name: "alpha".into(),
            generation: 1,
            code: Some(0),
        })
        .unwrap();
        assert_eq!(submit(&tx, "stop alpha", &budget).unwrap_err(), BUSY);
        assert_eq!(budget.used(), Budget::metadata_bytes());
        assert!(matches!(rx.try_recv(), Ok(Event::Exited { .. })));
        std::thread::scope(|scope| {
            let client = scope.spawn(|| submit(&tx, "status", &budget));
            let Event::Control { request, reply } =
                rx.recv_timeout(Duration::from_secs(5)).unwrap()
            else {
                panic!("expected status")
            };
            assert_eq!(request, "status");
            answer_test(reply, "no units\n");
            assert_eq!(client.join().unwrap().unwrap(), "no units\n");
        });
        assert_eq!(budget.used(), Budget::metadata_bytes());
    }

    #[test]
    fn the_client_refuses_a_partial_reply_when_the_next_read_wont_fit() {
        let short = Budget::with_reservation_limit(STORAGE, 1).unwrap();
        let mut bytes = receive_buffer(&short, "status").unwrap();
        let (client, mut server) = UnixStream::pair().unwrap();
        server.write_all(&[b'x'; ACK_SPACE + 1]).unwrap();
        server.shutdown(std::net::Shutdown::Write).unwrap();
        assert!(matches!(
            exchange(client, "status", &mut bytes),
            Err(ClientError::Refused("control storage unavailable"))
        ));
        let (client, mut server) = UnixStream::pair().unwrap();
        server.write_all(b"next\n").unwrap();
        server.shutdown(std::net::Shutdown::Write).unwrap();
        assert_eq!(exchange(client, "status", &mut bytes).unwrap(), "next\n");
    }

    #[test]
    fn a_client_secures_reply_storage_before_sending_a_command() {
        let short = Budget::with_reservation_limit(STORAGE, 0).unwrap();
        assert!(receive_buffer(&short, "reboot").is_err());
        let (client, mut server) = UnixStream::pair().unwrap();
        let mut empty = td_alloc::BudgetVec::new(&short).unwrap();
        assert!(exchange(client, "reboot", &mut empty).is_err());
        assert_eq!(server.read(&mut [0]).unwrap(), 0);
        let (client, mut server) = UnixStream::pair().unwrap();
        server.write_all(b"complete\n").unwrap();
        server.shutdown(std::net::Shutdown::Write).unwrap();
        let mut bytes = receive_buffer(&Budget::new(STORAGE).unwrap(), "status").unwrap();
        assert_eq!(
            exchange(client, "status", &mut bytes).unwrap(),
            "complete\n"
        );
    }

    #[test]
    fn request_framing_includes_the_newline_and_checks_only_the_first_line() {
        let mut buf = [0; MAX_REQUEST];
        let mut exact = vec![b'a'; MAX_REQUEST];
        exact[MAX_REQUEST - 1] = b'\n';
        assert_eq!(
            read_request(&mut &exact[..], &mut buf)
                .unwrap()
                .unwrap()
                .len(),
            MAX_REQUEST - 1
        );
        assert_eq!(
            read_request(&mut &b" status \n\xff"[..], &mut buf).unwrap(),
            Some("status")
        );
        assert!(read_request(&mut &b"\xff\n"[..], &mut buf).is_err());
        assert_eq!(read_request(&mut &b""[..], &mut buf).unwrap(), None);
        assert!(request_line(&["x".repeat(MAX_REQUEST)], &mut buf).is_none());
    }

    #[test]
    fn control_storage_refusal_does_not_run_the_command_or_poison_the_next_reply() {
        use crate::supervise::Runtime;
        let (units, problems) = crate::table::parse("[alpha]\ntype=oneshot\nexec=/bin/true\n");
        assert!(problems.is_empty(), "{problems:?}");
        let (mut runtime, _) = Runtime::new(units, "/unused");
        for (attempts, request, expected) in [
            (0, "stop alpha", UNAVAILABLE),
            (1, "stop alpha", "error: control storage unavailable\n"),
            (2, "stop alpha", "error: control storage unavailable\n"),
            (3, "status alpha", "alpha down pid=- failures=0\n"),
            (3, "stop alpha", "alpha: was not running; marked stopped\n"),
            (
                usize::MAX,
                "status alpha",
                "alpha stopped pid=- failures=0\n",
            ),
        ] {
            let (mut client, stream) = UnixStream::pair().unwrap();
            writeln!(client, "{request}").unwrap();
            let tx = runtime.events();
            let worker = std::thread::spawn(move || {
                let budget = Budget::with_reservation_limit(STORAGE, attempts).unwrap();
                serve_in(stream, &tx, Endpoint::Control, Ok(budget));
            });
            let start = std::time::Instant::now();
            while !worker.is_finished() {
                assert!(start.elapsed() < REPLY_TIMEOUT * 2);
                if let Some(event) = runtime.next_event(Duration::from_millis(10)) {
                    runtime.dispatch(event);
                }
            }
            worker.join().unwrap();
            let mut text = String::new();
            client.read_to_string(&mut text).unwrap();
            assert_eq!(text, expected);
        }
    }

    /// A request reaches the main loop and its reply reaches the client. The
    /// point is the round trip through the channel, not the verb.
    #[test]
    fn a_request_crosses_to_the_loop_and_the_reply_comes_back() {
        let (dir, path) = scratch("roundtrip");
        let listener = bind(&dir, &path).unwrap();
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            if let Some(Ok(stream)) = listener.incoming().next() {
                serve(stream, &tx, Endpoint::Control);
            }
        });

        let mut client = UnixStream::connect(&path).unwrap();
        client.write_all(b"status\n").unwrap();
        let event = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let Event::Control { request, reply } = event else {
            unreachable!("expected a control event")
        };
        assert_eq!(request, "status");
        answer_test(reply, "greeter ready pid=42 failures=0\n");

        let mut got = String::new();
        BufReader::new(client).read_line(&mut got).unwrap();
        assert_eq!(got, "greeter ready pid=42 failures=0\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A supervisor that is not accepting requests must ANSWER, not hang up
    /// silently. The operator reaching for this socket is usually doing so
    /// BECAUSE something is wrong, and a control tool that returns nothing
    /// tells them less than the error does.
    #[test]
    fn a_client_is_told_when_the_loop_is_not_accepting_requests() {
        let (dir, path) = scratch("gone");
        let listener = bind(&dir, &path).unwrap();
        let (tx, rx) = channel();
        // Exactly what a dead main loop looks like from this thread.
        drop(rx);
        std::thread::spawn(move || {
            if let Some(Ok(stream)) = listener.incoming().next() {
                serve(stream, &tx, Endpoint::Control);
            }
        });

        let mut client = UnixStream::connect(&path).unwrap();
        client.write_all(b"status\n").unwrap();
        let mut got = String::new();
        BufReader::new(client).read_line(&mut got).unwrap();
        assert!(
            got.starts_with("error: supervisor is not accepting requests"),
            "a client of a dead supervisor got {got:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The whole path, once: a real `Runtime`, a real socket, a real client.
    ///
    /// Every other test here stubs one end. This one asserts that a request
    /// typed at the socket reaches supervision state and comes back with what
    /// that state actually says — which is the only claim the socket makes.
    #[test]
    fn a_real_runtime_answers_a_real_client_over_a_real_socket() {
        use crate::supervise::Runtime;
        use crate::table::parse;

        let (dir, path) = scratch("e2e");
        let listener = bind(&dir, &path).unwrap();
        let (units, problems) = parse(
            "[alpha]\ntype=oneshot\nexec=/bin/true\ntimeout=30\n\
             [beta]\ntype=daemon\nexec=/bin/true\nafter=alpha\nrestart=always\n",
        );
        assert!(problems.is_empty(), "{problems:?}");
        let (mut rt, complaints) = Runtime::new(units, &path);
        assert!(complaints.is_empty(), "{complaints:?}");

        let tx = rt.events();
        std::thread::spawn(move || serve_forever(listener, &tx, Endpoint::Control));

        let ask = |request: &str| {
            let mut client = UnixStream::connect(&path).unwrap();
            client.write_all(format!("{request}\n").as_bytes()).unwrap();
            client
        };

        // The request has to be pumped by the loop's own dispatch, exactly as
        // `run` does it — the point is that nothing else touches the state.
        let client = ask("status");
        let event = rt.next_event(Duration::from_secs(5)).unwrap();
        rt.dispatch(event);
        let mut got = String::new();
        BufReader::new(client).read_to_string(&mut got).unwrap();
        assert!(
            got.contains("alpha down") && got.contains("beta down"),
            "status returned {got:?}"
        );

        // ...and a request that CHANGES state is visible in the next answer.
        let client = ask("stop alpha");
        let event = rt.next_event(Duration::from_secs(5)).unwrap();
        rt.dispatch(event);
        let mut got = String::new();
        BufReader::new(client).read_to_string(&mut got).unwrap();
        assert!(got.contains("was not running"), "stop returned {got:?}");

        let client = ask("status alpha");
        let event = rt.next_event(Duration::from_secs(5)).unwrap();
        rt.dispatch(event);
        let mut got = String::new();
        BufReader::new(client).read_to_string(&mut got).unwrap();
        assert!(
            got.starts_with("alpha stopped"),
            "the stop did not reach supervision state: {got:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// ...and when it is merely SLOW, the wait is bounded. Asserted on the
    /// constant rather than by sleeping through it: a test that waits out a
    /// real timeout costs that long on every run, which is how a suite stops
    /// being run.
    #[test]
    fn the_wait_for_a_reply_is_bounded() {
        assert!(
            REPLY_TIMEOUT > Duration::ZERO && REPLY_TIMEOUT <= Duration::from_secs(30),
            "REPLY_TIMEOUT is {REPLY_TIMEOUT:?}; it must be finite, and short enough \
             that a wedged supervisor gives an operator a diagnostic rather than a \
             hung shell"
        );
    }
}
