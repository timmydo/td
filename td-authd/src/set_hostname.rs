//! `set-hostname` (td-authd/DESIGN.md, "Elevation operations"): the public
//! intake at `/run/td-authd/1000/hostname` queues one requested name; request
//! `1e` describes it beside the saved name under a fresh nonce and approval
//! key; after the person's commit root saves the new name canonically.

use crate::backoff::{self, Backoff, Entry, Refused, Row, BACKING_OFF, REFUSED};
use crate::consent::time_setting;
use crate::consent::volume_setting;
use crate::consent::{Label, Operation, Request};
use crate::deployment::{bind_intake, unlink_intake};
use crate::elevation::{self, Table};
use crate::hostname::Hostname;
use crate::inspection::Inspection;
use crate::saved;
use crate::secret_sys as sys;
use crate::unlock::Event;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::AsFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Setting(String);
impl Setting {
    fn parse(text: &str) -> Result<Self, String> {
        Ok(Self(Self::validate(text)?.into()))
    }

    fn validate(text: &str) -> Result<&str, String> {
        if let Some(fingerprint) = text.strip_prefix("publisher ") {
            if !crate::consent::deployment_id(fingerprint) {
                return Err("invalid publisher fingerprint".into());
            }
        } else if let Some(blob) = text.strip_prefix("admin-key ") {
            if !crate::consent::admin_key(blob) {
                return Err("invalid admin public key".into());
            }
        } else if let Some(words) = text.strip_prefix("admin-update ") {
            if crate::consent::admin_update(words).is_none() {
                return Err("invalid admin update request".into());
            }
        } else if let Some(value) = text.strip_prefix("time ") {
            time_setting::Change::decode(value)?;
        } else if let Some(value) = text.strip_prefix("volume ") {
            volume_setting::Change::decode(value)?;
        } else if let Some(id) = text.strip_prefix(volume_setting::WRITE) {
            if volume_setting::write_id(id).is_none() {
                return Err("invalid disk write ID".into());
            }
        } else {
            Hostname::parse(text)?;
        }
        Ok(text)
    }
    fn name(&self) -> &str {
        &self.0
    }
    fn operation(&self) -> elevation::Operation {
        if self.0.starts_with("process ") {
            elevation::Operation::SignalProcesses
        } else if self.0.starts_with("publisher ") {
            elevation::Operation::ReplacePublisher
        } else if self.0.starts_with("admin-key ") {
            elevation::Operation::EnrollAdminKey
        } else if self.0.starts_with("admin-update ") {
            elevation::Operation::AdminUpdate
        } else if self.0.starts_with("time ") {
            elevation::Operation::ManageTime
        } else if self.0.starts_with("volume ") {
            elevation::Operation::ManageVolumes
        } else if self.0.starts_with(volume_setting::WRITE) {
            elevation::Operation::ReplaceMedia
        } else {
            elevation::Operation::SetHostname
        }
    }
    /// What a completed change still needs, or has set going.
    fn consequence(&self) -> &'static str {
        match self.operation() {
            elevation::Operation::SetHostname => " Hostname changes require a restart.",
            elevation::Operation::AdminUpdate => " The admin service started that job.",

            _ => "",
        }
    }
}

const NOFOLLOW: i32 = 0x20000;
const NONBLOCK: i32 = 0x800;
const SOCKET: &str = "/run/td-authd/1000/hostname";
const GREETING: &[u8; 8] = b"TDHST01\n";
/// The reply to a whole frame admitted; `backoff::Refused` gives a
/// refusal's.
const ADMITTED: u8 = 2;
/// The saved name, which `/etc/hostname` links to (td-install/INSTALLER.md).
const SAVED: &str = "/var/lib/td/hostname";
/// How long presentation and commit may take after selection.
const CONSENT: Duration = Duration::from_secs(120);
/// `td-disks apply` answers within forty-five seconds, whether or not its
/// mount is done, and starts none later: ended here, it changed nothing.
const VOLUME_APPLY: Duration = Duration::from_secs(60);
/// How long `td-disks approve-write` may take to reach the waiting writer.
/// The write itself is not waited for.
const WRITE_APPROVE: Duration = Duration::from_secs(15);
/// How long `td-admin` may take to submit an approved update job.
const ADMIN_SUBMIT: Duration = Duration::from_secs(15);

fn error(why: impl std::fmt::Display) -> io::Error {
    io::Error::other(why.to_string())
}
fn expires(seconds: u64) -> io::Result<Instant> {
    Instant::now()
        .checked_add(Duration::from_secs(seconds))
        .ok_or_else(|| error("hostname request deadline overflow"))
}

/// Request `1e`'s refusals before any description, each its `9e` byte.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Refusal {
    /// Nothing is queued, or the operation slot is busy.
    Nothing,
    /// The principal table refuses the owner or the requester, or cannot
    /// be read.
    Principal,
}

impl Refusal {
    pub fn answer(self) -> Vec<u8> {
        vec![
            0x9e,
            match self {
                Self::Nothing => 0,
                Self::Principal => 1,
            },
        ]
    }
}

/// The backoff as the intake last read it, and the last write that
/// failed, which refuses the intake until a later write succeeds.
struct Status {
    entry: Result<Entry, String>,
    unwritten: Option<String>,
}

impl Status {
    /// A write's result: its entry, or a refusal said on standard error
    /// that stays until a write succeeds.
    fn written(&mut self, result: Result<Entry, String>) -> Result<Entry, Refused> {
        match result {
            Ok(entry) => {
                self.entry = Ok(entry);
                self.unwritten = None;
                Ok(entry)
            }
            Err(why) => {
                diagnose(&why);
                self.unwritten = Some(why.clone());
                Err(Refused::Other(why))
            }
        }
    }
}

/// What the intake reads and writes: the saved name, its owner, the
/// backoff and the principal table.
pub(crate) struct Places {
    saved: PathBuf,
    owner: u32,
    backoff: Backoff,
    table: fn() -> Result<Table, String>,
    writes: &'static Path,
}

impl Places {
    fn system() -> Self {
        Self {
            saved: PathBuf::from(SAVED),
            owner: 0,
            backoff: Backoff::system(Row::Hostname),
            table: Table::load,
            writes: Path::new(volume_setting::WRITES),
        }
    }

    fn saved(&self) -> Result<Setting, String> {
        let name = saved::read_hostname(&self.saved, self.owner)?.ok_or("no saved hostname")?;
        Setting::parse(name.name())
    }

    /// The write that `id` names, as root's record in a directory only root
    /// can enter describes it.
    fn write(&self, requester: u32, id: &str) -> Result<Operation, String> {
        let gone = |_: io::Error| "no such disk write waits";
        let directory = std::fs::symlink_metadata(self.writes).map_err(gone)?;
        if !directory.is_dir()
            || directory.uid() != self.owner
            || directory.mode() & 0o7777 != 0o700
        {
            return Err("the disk writes' directory is not root's alone".into());
        }
        let mut path = [0; 128];
        let path = crate::allocation::format_into(
            &mut path,
            format_args!(
                "{}/{}{id}",
                self.writes.display(),
                volume_setting::WRITE_RECORD
            ),
        )
        .map_err(|_| "disk write record path")?;
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(NOFOLLOW | NONBLOCK)
            .open(path)
            .map_err(gone)?;
        let metadata = file.metadata().map_err(gone)?;
        if !metadata.is_file() || metadata.uid() != self.owner || metadata.mode() & 0o7777 != 0o600
        {
            return Err("the disk write's record is not root's".into());
        }
        let mut bytes = [0; volume_setting::WRITE_BYTES];
        let mut used = 0;
        while let Some(rest) = bytes.get_mut(used..).filter(|rest| !rest.is_empty()) {
            match file.read(rest).map_err(gone)? {
                0 => break,
                count => used += count,
            }
        }
        let mut labels = [[0; volume_setting::RAW_LABEL]; 2];
        let write = bytes
            .get(..used)
            .and_then(|bytes| std::str::from_utf8(bytes).ok())
            .and_then(|text| volume_setting::Write::parse(text, &mut labels))
            .filter(|write| volume_setting::write_id(id) == Some(write.id))
            .ok_or("malformed disk write record")?;
        let owned = |text| {
            crate::allocation::string_in(&crate::allocation::Alloc::UNLIMITED, text)
                .map_err(crate::refused)
        };
        Ok(Operation::WriteMedia {
            requester,
            id: write.id,
            disk: owned(write.disk)?,
            sequence: write.sequence,
            bytes: write.bytes,
            model: write.model.map(Label::model),
            serial: write.serial.map(Label::serial),
            holds: owned(write.holds)?,
        })
    }
}

/// An admitted request: the name and the requester's UID.
pub(crate) struct Ready {
    name: Setting,
    requester: u32,
}

impl Ready {
    pub fn operation(&self) -> elevation::Operation {
        self.name.operation()
    }
    pub fn requester(&self) -> u32 {
        self.requester
    }
}

struct Peer {
    pidfd: File,
    credentials: sys::Credentials,
    device: u64,
    inode: u64,
}

struct Pending {
    admission: crate::allocation::Alloc,
    stream: UnixStream,
    owner: u32,
    greeting: usize,
    bytes: Vec<u8>,
    peer: Option<Peer>,
    name: Option<Setting>,
    signal: Option<crate::process_signals::Plan>,
    acknowledged: bool,
    selected: bool,
    deadline: Option<Instant>,
}

impl Pending {
    fn new(
        admission: crate::allocation::Alloc,
        stream: UnixStream,
        owner: u32,
    ) -> io::Result<Self> {
        if sys::peer_uid(&stream)? != owner {
            return Err(error("hostname requester has the wrong UID"));
        }
        stream.set_nonblocking(true)?;
        sys::prepare_receiver(&stream)?;
        Ok(Self {
            stream,
            owner,
            greeting: 0,
            bytes: crate::allocation::with_capacity_in(&admission, 80)
                .map_err(|_| io::ErrorKind::OutOfMemory)?,
            admission,
            peer: None,
            name: None,
            signal: None,
            acknowledged: false,
            selected: false,
            deadline: Some(expires(5)?),
        })
    }

    fn sender(&mut self, sender: sys::Sender) -> io::Result<()> {
        if sender.credentials.uid != self.owner || sender.descriptor.is_some() {
            return Err(error("hostname request has a foreign sender or descriptor"));
        }
        sys::alive(sender.pidfd.as_fd())?;
        let pidfd = File::from(sender.pidfd);
        let metadata = pidfd.metadata()?;
        if let Some(peer) = &self.peer {
            if sender.credentials != peer.credentials
                || metadata.dev() != peer.device
                || metadata.ino() != peer.inode
            {
                return Err(error("hostname sender changed"));
            }
            sys::alive(peer.pidfd.as_fd())?;
        } else {
            self.peer = Some(Peer {
                pidfd,
                credentials: sender.credentials,
                device: metadata.dev(),
                inode: metadata.ino(),
            });
        }
        Ok(())
    }

    fn live(&self) -> io::Result<()> {
        if self
            .deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            return Err(error("hostname request expired"));
        }
        if let Some(peer) = &self.peer {
            sys::alive(peer.pidfd.as_fd())?;
        }
        Ok(())
    }

    /// One length byte, then 1 to 63 name bytes `Hostname::parse` admits;
    /// `admit` then decides: its success sends admission byte 02, and its
    /// refusal that refusal's byte before the connection closes.
    fn poll(
        &mut self,
        admit: impl FnOnce(&Setting) -> Result<(), Refused>,
        prepare: impl Fn(
            &crate::allocation::Alloc,
            &[u8],
            &UnixStream,
            i32,
        ) -> Result<crate::process_signals::Plan, String>,
    ) -> io::Result<()> {
        let mut admit = Some(admit);
        self.live()?;
        for _ in 0..4 {
            if self.greeting < GREETING.len() {
                match self.stream.write(
                    GREETING
                        .get(self.greeting..)
                        .ok_or_else(|| error("hostname greeting cursor"))?,
                ) {
                    Ok(0) => return Err(error("hostname requester disconnected")),
                    Ok(count) => self.greeting += count,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                    Err(e) => return Err(e),
                }
                continue;
            }
            if self.name.is_some() {
                if !self.acknowledged {
                    match self.stream.write(&[ADMITTED]) {
                        Ok(1) => {
                            self.acknowledged = true;
                            self.deadline = Some(expires(60)?);
                        }
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                        _ => return Err(error("hostname admission reply failed")),
                    }
                    continue;
                }
                let mut byte = [0];
                return match sys::receive(&self.stream, &mut byte) {
                    Err(e)
                        if matches!(
                            e.kind(),
                            io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                        ) =>
                    {
                        Ok(())
                    }
                    _ => Err(error("hostname requester disconnected or sent extra bytes")),
                };
            }
            let expected = match self.bytes.first() {
                Some(&length) if (1..=79).contains(&length) => usize::from(length) + 1,
                Some(255) if self.bytes.len() < 3 => 3,
                Some(255) => {
                    let size = self
                        .bytes
                        .get(1..3)
                        .and_then(|bytes| <[u8; 2]>::try_from(bytes).ok())
                        .map(u16::from_be_bytes)
                        .map(usize::from)
                        .filter(|n| (1..=crate::process_signals::FRAME).contains(n))
                        .ok_or_else(|| error("invalid process signal frame"))?;
                    size + 3
                }
                Some(_) => return Err(error("invalid hostname request length")),
                None => 1,
            };
            if self.bytes.len() == expected && expected > 1 {
                let name = if self.bytes.first() == Some(&255) {
                    let body = self
                        .bytes
                        .get(3..)
                        .ok_or_else(|| error("missing process signal body"))?;
                    let plan = prepare(
                        &self.admission,
                        body,
                        &self.stream,
                        self.peer
                            .as_ref()
                            .ok_or_else(|| error("missing sender"))?
                            .credentials
                            .pid,
                    )
                    .map_err(|why| {
                        if why.is_empty() {
                            io::ErrorKind::OutOfMemory.into()
                        } else {
                            io::Error::other(why)
                        }
                    })?;
                    let mut name = String::new();
                    crate::allocation::reserve_string_in(
                        &self.admission,
                        &mut name,
                        "process ".len() + plan.summary().len(),
                    )
                    .map_err(|_| io::ErrorKind::OutOfMemory)?;
                    crate::allocation::push_str_in(&self.admission, &mut name, "process ")
                        .and_then(|()| {
                            crate::allocation::push_str_in(
                                &self.admission,
                                &mut name,
                                plan.summary(),
                            )
                        })
                        .map_err(|_| io::ErrorKind::OutOfMemory)?;
                    let name = Setting(name);
                    self.signal = Some(plan);
                    name
                } else {
                    let text = std::str::from_utf8(
                        self.bytes
                            .get(1..)
                            .ok_or_else(|| error("missing hostname"))?,
                    )
                    .map_err(error)?;
                    let name = Setting::validate(text).map_err(error)?;
                    Setting(
                        crate::allocation::string_in(&self.admission, name)
                            .map_err(|_| io::ErrorKind::OutOfMemory)?,
                    )
                };
                let admit = admit
                    .take()
                    .ok_or_else(|| error("hostname admitted twice"))?;
                if let Err(refused) = admit(&name) {
                    let _ = self.stream.write(&[refused.byte()]);
                    return Err(error(refused));
                }
                self.name = Some(name);
                return self.live();
            }
            let mut bytes = [0; 2048];
            let remaining = expected
                .checked_sub(self.bytes.len())
                .ok_or_else(|| error("invalid hostname cursor"))?;
            let bytes = bytes
                .get_mut(..remaining.min(2048))
                .ok_or_else(|| error("hostname frame overflow"))?;
            match sys::receive(&self.stream, bytes) {
                Ok((count, sender)) => {
                    self.sender(sender)?;
                    crate::allocation::reserve_vec_exact(
                        &self.admission,
                        &mut self.bytes,
                        remaining,
                    )
                    .map_err(|_| io::ErrorKind::OutOfMemory)?;
                    crate::allocation::extend_from_slice_in(
                        &self.admission,
                        &mut self.bytes,
                        bytes
                            .get(..count)
                            .ok_or_else(|| error("hostname receive count"))?,
                    )
                    .map_err(|_| io::ErrorKind::OutOfMemory)?;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(e) => return Err(e),
            }
        }
        self.live()
    }
}

/// A requested name is admitted only outside the backoff, when it is not
/// the saved name and the table grants its requester `set-hostname`, and
/// only once the backoff counts it, so a request that later ends any way
/// but approval, a teardown or crash included, has counted.
fn admit(
    places: &Places,
    status: &mut Status,
    requester: u32,
    name: &Setting,
) -> Result<(), Refused> {
    let now = backoff::now();
    status.entry = places.backoff.read();
    let entry = match &status.entry {
        Ok(entry) => *entry,
        Err(why) => {
            diagnose(why);
            return Err(Refused::Other(why.clone()));
        }
    };
    // Only a deadline cut to its bound is written back.
    let entry = if entry.clamped(now) == entry {
        entry
    } else {
        status.written(places.backoff.clamp(entry, now))?
    };
    if entry.refuses(now) {
        return Err(Refused::Backoff);
    }
    if name.operation() == elevation::Operation::SetHostname
        && &places.saved().map_err(Refused::Other)? == name
    {
        return Err(Refused::Other(
            "the requested name is the saved name".into(),
        ));
    }
    if !(places.table)()
        .map_err(Refused::Other)?
        .grants(requester, name.operation())
    {
        return Err(Refused::Other(
            "the principal table does not grant the requester".into(),
        ));
    }
    status.written(places.backoff.admitted(entry, now))?;
    Ok(())
}

/// A backoff that cannot be read or written refuses the intake, said on
/// the authority's standard error.
fn diagnose(why: &str) {
    let _ = writeln!(io::stderr(), "td-authd: hostname intake refused: {why}");
}

pub(crate) struct Intake {
    listener: UnixListener,
    owner: u32,
    places: Places,
    pending: Option<Pending>,
    in_flight: bool,
    identity: (u64, u64),
    status: Status,
}

impl Intake {
    /// Credential preparation has already admitted these root-owned parents.
    pub fn bind(owner: u32) -> Result<Self, String> {
        if owner != 1000 {
            return Err("unsupported hostname requester".into());
        }
        let (listener, identity) = bind_intake(SOCKET, owner)?;
        let places = Places::system();
        let status = Status {
            entry: places.backoff.read(),
            unwritten: None,
        };
        Ok(Self {
            listener,
            owner,
            places,
            pending: None,
            in_flight: false,
            identity,
            status,
        })
    }

    pub fn tick(&mut self) {
        self.tick_with(crate::process_signals::Plan::prepare);
    }

    fn tick_with(
        &mut self,
        prepare: impl Fn(
            &crate::allocation::Alloc,
            &[u8],
            &UnixStream,
            i32,
        ) -> Result<crate::process_signals::Plan, String>,
    ) {
        if let Ok((stream, _)) = self.listener.accept() {
            if self.pending.is_none() && !self.in_flight {
                self.pending =
                    Pending::new(crate::allocation::Alloc::UNLIMITED, stream, self.owner).ok();
            }
        }
        let Self {
            pending,
            places,
            status,
            owner,
            ..
        } = self;
        let Some(request) = pending.as_mut() else {
            return;
        };
        // An admitted request counted at admission, however it ends.
        if request
            .poll(|name| admit(places, status, *owner, name), prepare)
            .is_err()
        {
            *pending = None;
        }
    }

    /// Root's `9f` answer: `01` while an admitted request waits, else `00`,
    /// or `02` while the backoff cannot be read or its last write failed;
    /// then the count of requests that ended unapproved, at most 255, which
    /// leaves out the one admitted and not yet ended. A backoff that could
    /// not be read is read again first.
    pub fn state(&mut self) -> [u8; 3] {
        if self.status.entry.is_err() {
            self.status.entry = self.places.backoff.read();
        }
        let waiting = self.pending.as_ref().is_some_and(|pending| {
            pending.acknowledged && !pending.selected && pending.live().is_ok()
        });
        let open = self
            .pending
            .as_ref()
            .is_some_and(|pending| pending.name.is_some());
        match (&self.status.entry, &self.status.unwritten) {
            (Ok(entry), None) => [
                0x9f,
                u8::from(waiting),
                u8::try_from(entry.count().saturating_sub(u32::from(open))).unwrap_or(u8::MAX),
            ],
            _ => [0x9f, 2, 0],
        }
    }

    pub fn queued_operation(&self) -> Option<elevation::Operation> {
        self.pending.as_ref()?.name.as_ref().map(Setting::operation)
    }

    pub fn select(&mut self) -> Result<Ready, String> {
        self.tick();
        let pending = self.pending.as_mut().ok_or("no pending hostname change")?;
        if !pending.acknowledged || pending.selected {
            return Err("hostname change is not selectable".into());
        }
        pending.live().map_err(|e| e.to_string())?;
        let name = pending.name.as_ref().ok_or("incomplete hostname request")?;
        let requester = pending
            .peer
            .as_ref()
            .map(|peer| peer.credentials.uid)
            .ok_or("hostname request without a sender")?;
        let ready = Ready {
            name: Setting(
                crate::allocation::string_in(&pending.admission, name.name())
                    .map_err(crate::refused)?,
            ),
            requester,
        };
        pending.selected = true;
        pending.deadline = Some(expires(120).map_err(|e| e.to_string())?);
        self.in_flight = true;
        Ok(ready)
    }

    /// The description of `ready` beside the saved name; the backoff
    /// counted it at admission.
    pub fn describe(&mut self, owner: u32, ready: Ready) -> Result<Change, String> {
        if ready.operation() == elevation::Operation::SignalProcesses {
            let plan = self
                .pending
                .as_mut()
                .and_then(|pending| pending.signal.take())
                .ok_or("missing pinned signal set")?;
            let mut change = Change::start(owner, ready, Setting(String::new()), &self.places)?;
            change.signal = Some(plan);
            return Ok(change);
        }
        let old = self.places.saved()?;
        Change::start(owner, ready, old, &self.places)
    }

    pub fn selected_alive(&self) -> bool {
        self.pending
            .as_ref()
            .is_some_and(|pending| pending.selected && pending.live().is_ok())
    }

    pub fn committed(&mut self) {
        if let Some(pending) = &mut self.pending {
            pending.deadline = None;
        }
    }

    pub fn finish(&mut self, success: bool) {
        self.in_flight = false;
        if let Some(mut pending) = self.pending.take() {
            let _ = pending.stream.write(&[u8::from(success)]);
        }
        // An approval cleared the backoff; a failed write stays.
        self.status.entry = self.places.backoff.read();
    }
}

impl Drop for Intake {
    fn drop(&mut self) {
        unlink_intake(SOCKET, self.identity);
    }
}

pub(crate) fn request(name: &str) -> Result<(), String> {
    let name = Setting::parse(name)?;
    let mut stream = UnixStream::connect(SOCKET)
        .map_err(|e| format!("connect to the hostname authority: {e}"))?;
    if sys::peer_uid(&stream).map_err(|e| e.to_string())? != 0 {
        return Err("hostname authority is not root".into());
    }
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .map_err(|e| e.to_string())?;
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .map_err(|e| e.to_string())?;
    let mut greeting = [0; 8];
    stream
        .read_exact(&mut greeting)
        .map_err(|e| format!("hostname admission unavailable (busy or disconnected): {e}"))?;
    if &greeting != GREETING {
        return Err("unsupported hostname authority".into());
    }
    let mut bytes = Vec::with_capacity(80);
    bytes.push(u8::try_from(name.name().len()).map_err(|e| e.to_string())?);
    bytes.extend_from_slice(name.name().as_bytes());
    stream.write_all(&bytes).map_err(|e| e.to_string())?;
    let mut reply = [0];
    stream
        .read_exact(&mut reply)
        .map_err(|e| format!("hostname change was not admitted (disconnected): {e}"))?;
    match reply {
        [ADMITTED] => (),
        [BACKING_OFF] => {
            return Err(
                "hostname change was not admitted: the intake is backing off \
                 after unapproved requests"
                    .into(),
            )
        }
        [REFUSED] => {
            return Err(
                "hostname change was not admitted: the name is the current one, \
                 or the principal table or an unusable backoff refuses it"
                    .into(),
            )
        }
        _ => return Err("hostname change was not admitted".into()),
    }
    let mut out = io::stdout();
    match name.operation() {
        elevation::Operation::ReplaceMedia => writeln!(
            out,
            "The disk write waits for you. Press Ctrl+Alt+Escape, then H to review it."
        ),
        _ => writeln!(
            out,
            "A settings change to {} waits. Press Ctrl+Alt+Escape, then H to review it.",
            name.name()
        ),
    }
    .map_err(|e| e.to_string())?;
    stream
        .set_read_timeout(Some(Duration::from_secs(3600)))
        .map_err(|e| e.to_string())?;
    stream
        .read_exact(&mut reply)
        .map_err(|e| format!("hostname change ended without a completion receipt: {e}"))?;
    let write = name.operation() == elevation::Operation::ReplaceMedia;
    match (reply == [1], write) {
        (true, true) => writeln!(io::stdout(), "The disk write was approved."),
        (true, false) => writeln!(
            io::stdout(),
            "Settings change completed: {}.{}",
            name.name(),
            name.consequence()
        ),
        (false, true) => return Err("the disk write was declined, expired or failed".into()),
        (false, false) => return Err("hostname change was declined, expired or failed".into()),
    }
    .map_err(|e| e.to_string())
}

pub(crate) struct Change {
    request: Request,
    saved: PathBuf,
    owner: u32,
    backoff: Backoff,
    presented: bool,
    committed: bool,
    deadline: Instant,
    result: Option<bool>,
    helper: Option<Inspection>,
    signal: Option<crate::process_signals::Plan>,
}

impl Change {
    /// Tag 12 for `ready` beside `old`, under a fresh nonce drawn from
    /// `/dev/urandom`.
    fn start(owner: u32, ready: Ready, old: Setting, places: &Places) -> Result<Self, String> {
        let mut nonce = [0; 32];
        File::open("/dev/urandom")
            .and_then(|mut random| random.read_exact(&mut nonce))
            .map_err(|e| format!("draw the hostname change's nonce: {e}"))?;
        Self::drawn(owner, ready, old, places, nonce)
    }

    fn drawn(
        owner: u32,
        ready: Ready,
        old: Setting,
        places: &Places,
        nonce: [u8; 32],
    ) -> Result<Self, String> {
        let request = Request::new(
            nonce,
            owner,
            if ready.name.name().starts_with("process ") {
                let mut setting = ready.name.0;
                setting.drain(.."process ".len());
                Operation::SignalProcesses {
                    requester: ready.requester,
                    setting,
                }
            } else if let Some(fingerprint) = ready.name.name().strip_prefix("publisher ") {
                Operation::ReplacePublisher {
                    requester: ready.requester,
                    fingerprint: fingerprint.into(),
                }
            } else if let Some(blob) = ready.name.name().strip_prefix("admin-key ") {
                Operation::EnrollAdminKey {
                    requester: ready.requester,
                    blob: blob.into(),
                }
            } else if let Some(words) = ready.name.name().strip_prefix("admin-update ") {
                let (source, reboot) =
                    crate::consent::admin_update(words).ok_or("invalid admin update request")?;
                Operation::AdminUpdate {
                    requester: ready.requester,
                    source,
                    reboot,
                }
            } else if let Some(setting) = ready.name.name().strip_prefix("time ") {
                Operation::ManageTime {
                    requester: ready.requester,
                    setting: setting.into(),
                }
            } else if let Some(setting) = ready.name.name().strip_prefix("volume ") {
                Operation::ManageVolumes {
                    requester: ready.requester,
                    setting: setting.into(),
                }
            } else if let Some(id) = ready.name.name().strip_prefix(volume_setting::WRITE) {
                places.write(ready.requester, id)?
            } else {
                Operation::SetHostname {
                    requester: ready.requester,
                    old: old.name().into(),
                    new: ready.name.name().into(),
                }
            },
        )?;
        Ok(Self {
            request,
            saved: places.saved.clone(),
            owner: places.owner,
            backoff: places.backoff.clone(),
            presented: false,
            committed: false,
            deadline: Instant::now()
                .checked_add(CONSENT)
                .ok_or("hostname change deadline overflow")?,
            result: None,
            helper: None,
            signal: None,
        })
    }

    pub fn request(&self) -> &Request {
        &self.request
    }

    fn admit(&self, request: &Request) -> Result<(), String> {
        if request != &self.request
            || self.result.is_some()
            || self.committed
            || Instant::now() >= self.deadline
        {
            return Err("stale hostname consent".into());
        }
        Ok(())
    }

    pub fn presented(&mut self, request: &Request) -> Result<(), String> {
        self.admit(request)?;
        if self.presented {
            return Err("duplicate hostname presentation".into());
        }
        self.presented = true;
        Ok(())
    }

    /// The commit consumes the confirmation before anything else, so a
    /// retry is a new request; the approval then clears the backoff, and
    /// only a saved name still the old one is replaced.
    pub fn commit(&mut self, request: &Request) -> Result<(), String> {
        self.admit(request)?;
        if !self.presented {
            return Err("hostname change was not presented".into());
        }
        if let Operation::SignalProcesses { setting, .. } = self.request.operation() {
            let plan = self
                .signal
                .as_mut()
                .filter(|p| p.summary() == setting)
                .ok_or("signal set changed")?;
            self.committed = true;
            self.result = Some(false);
            self.backoff.approved()?;
            plan.approve()?;
            self.result = None;
            return Ok(());
        }
        if let Operation::ReplacePublisher { fingerprint, .. } = self.request.operation() {
            self.committed = true;
            self.result = Some(false);
            self.backoff.approved()?;
            let mut command = Command::new("/bin/td-admin");
            command.args(["accept-publisher", fingerprint]);
            self.helper = Some(Inspection::printing(command, 511, Duration::from_secs(30))?);
            self.result = None;
            return Ok(());
        }
        if let Operation::EnrollAdminKey { blob, .. } = self.request.operation() {
            self.committed = true;
            self.result = Some(false);
            self.backoff.approved()?;
            let mut command = Command::new("/bin/td-admin");
            command.args(["accept-key", blob]);
            self.helper = Some(Inspection::printing(command, 511, Duration::from_secs(10))?);
            self.result = None;
            return Ok(());
        }
        if let Operation::AdminUpdate { source, reboot, .. } = self.request.operation() {
            self.committed = true;
            self.result = Some(false);
            self.backoff.approved()?;
            let mut command = Command::new("/bin/td-admin");
            command
                .arg("submit")
                .args(crate::consent::admin_update_words(*source, *reboot));
            // The client's own exchange with the service is bounded inside
            // this: two seconds to send, ten to answer.
            self.helper = Some(Inspection::printing(command, 511, ADMIN_SUBMIT)?);
            self.result = None;
            return Ok(());
        }
        if let Operation::ManageTime { setting, .. } = self.request.operation() {
            let change = time_setting::Change::decode(setting)?;
            self.committed = true;
            self.result = Some(false);
            self.backoff.approved()?;
            let mut command = Command::new("/bin/td-time");
            command.args(["apply", change.action(), &change.value()?]);
            self.helper = Some(Inspection::printing(command, 511, Duration::from_secs(10))?);
            self.result = None;
            return Ok(());
        }
        if let Operation::ManageVolumes { setting, .. } = self.request.operation() {
            let change = volume_setting::Change::decode(setting)?;
            self.committed = true;
            self.result = Some(false);
            self.backoff.approved()?;
            let mut command = Command::new("/bin/td-disks");
            command.arg("apply").args(change.words());
            // A mount that takes longer goes on by itself.
            self.helper = Some(Inspection::printing(command, 511, VOLUME_APPLY)?);
            self.result = None;
            return Ok(());
        }
        if let Operation::WriteMedia { id, .. } = self.request.operation() {
            let mut text = [0; 32];
            let id = crate::allocation::format_into(
                &mut text,
                format_args!("{}", volume_setting::Hex(id)),
            )
            .map_err(|_| "disk write ID")?;
            self.committed = true;
            self.result = Some(false);
            self.backoff.approved()?;
            let mut command = Command::new("/bin/td-disks");
            command.args(["approve-write", id]);
            self.helper = Some(Inspection::printing(command, 511, WRITE_APPROVE)?);
            self.result = None;
            return Ok(());
        }
        let Operation::SetHostname { old, new, .. } = self.request.operation() else {
            return Err("invalid hostname description".into());
        };
        self.committed = true;
        self.result = Some(save(&self.saved, self.owner, &self.backoff, old, new).is_ok());
        Ok(())
    }

    pub fn cancel(&mut self) -> Result<(), String> {
        if !self.committed {
            self.result = Some(false);
        }
        Ok(())
    }

    pub fn poll(&mut self) -> Result<Event, String> {
        if let Some(plan) = self.signal.as_mut().filter(|_| self.committed) {
            if self.result.is_none() {
                self.result = plan.advance(&mut self.helper)?;
            }
            return Ok(match self.result {
                Some(true) => Event::Complete,
                Some(false) => {
                    Event::Failed("signal delivery ended before every result was reported".into())
                }
                None => Event::Waiting,
            });
        }
        if let Some(helper) = &mut self.helper {
            match helper.finished()? {
                None => return Ok(Event::Waiting),
                Some(result) => {
                    self.result = Some(result.is_some());
                    self.helper = None;
                }
            }
        }
        if !self.committed && Instant::now() >= self.deadline {
            self.cancel()?;
        }
        Ok(match self.result {
            Some(true) => Event::Complete,
            Some(false) => Event::Failed("hostname change cancelled, refused or failed".into()),
            None if self.presented => Event::Commit(self.request.clone()),
            None => Event::Present(self.request.clone()),
        })
    }
}

fn save(path: &Path, owner: u32, backoff: &Backoff, old: &str, new: &str) -> Result<(), String> {
    backoff.approved()?;
    let saved = saved::read_hostname(path, owner)?.ok_or("no saved hostname")?;
    if saved.name() != old {
        return Err("the saved hostname changed since it was shown".into());
    }
    saved::write_hostname(path, &Hostname::parse(new)?)
}

#[cfg(test)]
#[path = "../tests/set_hostname.rs"]
pub(crate) mod tests;
