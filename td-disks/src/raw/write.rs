//! An image over a disk's bytes, after one trusted consent to it.
//!
//! The first `STEP` is cleared when the write begins and written last, once
//! everything came and is on the disk: so whatever ends a write early leaves
//! no partition table that names half an image.

use super::read::refusal;
use super::{
    admission, ask, attribute, connection_ended, label, piece, say, told, under, Blocks, Disk,
    Lines, Pace, Pieces, Progress, Stop, O_NOFOLLOW, O_NONBLOCK, STEP,
};
use crate::setting::{self, Hex, Write as Record, HOLDS_BYTES, RAW_LABEL, WRITE_BYTES};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{SocketAddr, UnixDatagram, UnixStream};
use std::path::{Path, PathBuf};
use std::process::Child;
use std::time::Duration;
use td_disks_model::media::{label_name, Media};
use td_primitives::sha::{Digest, Sha256};

/// The child's verb and the approval's, shared with `main`'s router.
pub const VERB: &str = "raw-write";
pub const APPROVE: &str = "approve-write";
/// How often a waiting side looks at what else may have happened.
const TICK: Duration = Duration::from_millis(100);
/// How long the approval's own exchange with the writer may take.
const ANSWER: Duration = Duration::from_secs(10);
/// What the approval's helper sends to the writer.
const APPROVAL: &[u8] = b"approve";
/// More of a disk's partitions than fit the row are told as "more".
const MORE: &str = "; more";

/// The files in `setting::WRITES`, which only root can enter, by which a
/// write that waits is described and approved. The record is there from
/// before the child starts until the approval is used, so one that is left
/// says that nothing was written.
pub struct Wait {
    record: PathBuf,
    socket: PathBuf,
    /// The socket the approval comes from. Its owner is the approver.
    approver: PathBuf,
}

impl Wait {
    pub fn new(dir: &Path, id: &[u8; 16]) -> Self {
        let mut name = [0; 48];
        let mut named = |end: &str| {
            td_alloc::format_into(
                &mut name,
                format_args!("{}{}{end}", setting::WRITE_RECORD, Hex(id)),
            )
            .map_or_else(|_| PathBuf::new(), |name| under(dir, name))
        };
        Self {
            record: named(""),
            socket: named(".s"),
            approver: named(".a"),
        }
    }

    fn dir(&self) -> &Path {
        self.record.parent().unwrap_or(Path::new("/"))
    }

    /// Make the record, still empty, for root alone, in a directory that is.
    pub fn create(&self) -> io::Result<()> {
        td_fs::private_dir(self.dir())?;
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&self.record)?
            .set_permissions(fs::Permissions::from_mode(0o600))
    }

    /// Remove them, and say whether the record was still there.
    pub fn remove(&self) -> bool {
        for socket in [&self.socket, &self.approver] {
            let _ = fs::remove_file(socket);
        }
        fs::remove_file(&self.record).is_ok()
    }

    /// Whether a message came from root's helper: it was sent from the
    /// socket at `approver`, whose owner the kernel set to the user that
    /// bound it, and that is this process's own user, root.
    fn is_roots(&self, sender: &SocketAddr) -> bool {
        let owner = || fs::metadata("/proc/self").map(|own| own.uid());
        sender.as_pathname() == Some(self.approver.as_path())
            && td_fs::check_private_dir(self.dir()).is_ok()
            && fs::symlink_metadata(&self.approver).is_ok_and(|socket| {
                socket.file_type().is_socket() && owner().is_ok_and(|own| own == socket.uid())
            })
    }
}

/// Remove what a `media-serve` that ended left in `dir`.
pub fn sweep(dir: &Path) {
    if td_fs::check_private_dir(dir).is_err() {
        return;
    }
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = entry.file_name();
        if name
            .to_str()
            .is_some_and(|name| name.starts_with(setting::WRITE_RECORD))
        {
            let _ = fs::remove_file(under(dir, name.to_str().unwrap_or_default()));
        }
    }
}

/// A new write's ID.
pub fn draw() -> io::Result<[u8; 16]> {
    let mut id = [0; 16];
    File::open("/dev/urandom")?.read_exact(&mut id)?;
    Ok(id)
}

/// What the person is shown of a disk.
pub struct Shown {
    model: Option<([u8; RAW_LABEL], usize)>,
    serial: Option<([u8; RAW_LABEL], usize)>,
    holds: String,
}

impl Shown {
    /// The disk's own names from sysfs, and what `identify` finds on its
    /// partitions, or on the whole disk when it has none.
    pub fn of(
        sys: &Path,
        dev: &Path,
        name: &str,
        identify: impl Fn(File) -> Result<Option<(Media, Option<String>)>, String>,
    ) -> Result<Self, Stop> {
        let entry = under(sys, name);
        let device = under(&entry, "device");
        let serial = label(&under(&device, "serial")).or_else(|| {
            // The USB device is above the SCSI one, and has its vendor's ID.
            let real = fs::canonicalize(&device).ok()?;
            let usb = real.ancestors().find(|at| under(at, "idVendor").exists())?;
            label(&under(usb, "serial"))
        });
        let model = label(&under(&device, "model")).or_else(|| label(&under(&device, "name")));
        let mut holds = Holds::default();
        let look = |name: &str| {
            let answer = fs::OpenOptions::new()
                .read(true)
                .custom_flags(O_NOFOLLOW | O_NONBLOCK)
                .open(under(dev, name))
                .map_err(|_| String::new())
                .and_then(&identify);
            let mut text = [0; HOLDS_BYTES];
            let told = match &answer {
                // The worker says what the disk's bytes made of it, so its
                // label goes through root's own rule, as a mount point's does.
                Ok(Some((media, label))) => match label.as_deref().and_then(label_name) {
                    Some(label) => {
                        td_alloc::format_into(&mut text, format_args!("{} {label}", media.word()))
                    }
                    None => Ok(media.word()),
                },
                Ok(None) => Ok("unknown"),
                Err(_) => Ok("unreadable"),
            };
            td_alloc::string_in(&admission(), told.unwrap_or("unknown")).map_err(|_| Stop::Memory)
        };
        let system = |e| Stop::System("the disk's partitions", e);
        let mut parts = partitions(&entry, name)
            .map_err(system)?
            .into_iter()
            .peekable();
        while let Some(part) = parts.next().filter(|_| !holds.full) {
            holds.add(&look(&part)?, parts.peek().is_none())?;
        }
        if holds.text.is_empty() {
            let whole = look(name)?;
            let told = match whole.as_str() {
                "unknown" => "nothing td knows",
                known => known,
            };
            holds.add(told, true)?;
        }
        Ok(Self {
            model,
            serial,
            holds: holds.text,
        })
    }
}

impl Shown {
    pub fn holds(&self) -> &str {
        &self.holds
    }
}

/// The names of a disk's partitions, in their order.
pub(crate) fn partitions(entry: &Path, disk: &str) -> io::Result<Vec<String>> {
    let mut found: Vec<(u32, String)> = Vec::new();
    for child in fs::read_dir(entry)? {
        let child = child?.file_name();
        let Some(name) = child.to_str().filter(|name| name.starts_with(disk)) else {
            continue;
        };
        let number = attribute(&under(&under(entry, name), "partition"));
        if let Some(number) = number.and_then(|number| number.parse().ok()) {
            let name =
                td_alloc::string_in(&admission(), name).map_err(|_| io::ErrorKind::OutOfMemory)?;
            td_alloc::push_in(&admission(), &mut found, (number, name))
                .map_err(|_| io::ErrorKind::OutOfMemory)?;
        }
    }
    found.sort_unstable();
    let mut names = Vec::new();
    td_alloc::reserve_vec(&admission(), &mut names, found.len())
        .map_err(|_| io::ErrorKind::OutOfMemory)?;
    for (_, name) in found {
        td_alloc::push_in(&admission(), &mut names, name)
            .map_err(|_| io::ErrorKind::OutOfMemory)?;
    }
    Ok(names)
}

/// Partitions' contents in the prompt's one row.
#[derive(Default)]
struct Holds {
    text: String,
    full: bool,
}

impl Holds {
    /// The `last` one needs no room for "more" behind it.
    fn add(&mut self, held: &str, last: bool) -> Result<(), Stop> {
        let gap = if self.text.is_empty() { "" } else { "; " };
        let more = if last { "" } else { MORE };
        let add = |text: &mut String, part: &str| {
            td_alloc::push_str_in(&admission(), text, part).map_err(|_| Stop::Memory)
        };
        if self.text.len() + gap.len() + held.len() + more.len() > HOLDS_BYTES {
            self.full = true;
            return add(&mut self.text, MORE);
        }
        add(&mut self.text, gap)?;
        add(&mut self.text, held)
    }
}

/// What came of a write that began.
struct Ended {
    /// The first `STEP` is clear.
    cleared: bool,
    stop: Stop,
}

/// The child's half. `ask` with the write's ID, its disk's size and what is
/// on it; once approved `began`; then the image comes in pieces and a last
/// line, and the answer is `done`, or why not.
///
/// `released` runs when the disk's claim is given up after a write began.
pub fn serve(
    caller: &UnixStream,
    disk: Result<(Disk, Shown), Stop>,
    (name, id): (&str, &[u8; 16]),
    wait: &Wait,
    released: impl FnOnce() -> bool,
) -> Result<(), Stop> {
    let ready = disk.and_then(|(disk, shown)| {
        let listener = describe(&disk, &shown, (name, id), wait)?;
        Ok((disk, shown, listener))
    });
    let (disk, shown, listener) = match ready {
        Ok(ready) => ready,
        Err(stop) => {
            say(caller, format_args!("error {stop}"))?;
            return Err(stop);
        }
    };
    say(
        caller,
        format_args!("ask {} {} {}", Hex(id), disk.bytes, shown.holds),
    )?;
    if let Err(stop) = approved(caller, &disk, &listener, wait) {
        if !matches!(stop, Stop::Caller) {
            say(caller, format_args!("error {stop}"))?;
        }
        return Err(stop);
    }
    drop(listener);
    say(caller, format_args!("began"))?;
    let done = write(caller, &disk);
    // The partitions are read again after a write that failed too: the old
    // ones are gone.
    let same = disk.same().is_ok();
    drop(disk);
    let read = same && released();
    match done {
        Ok((bytes, filled)) => {
            let word = if read { "read" } else { "stale" };
            say(caller, format_args!("done {bytes} {filled} {word}"))
        }
        Err(Ended { cleared, stop }) => {
            // A caller that ended its image early still listens.
            let word = if cleared { "cut" } else { "error" };
            let _ = say(caller, format_args!("{word} {stop}"));
            Err(stop)
        }
    }
}

/// Fill the record and open the approval's socket, root's alone.
fn describe(
    disk: &Disk,
    shown: &Shown,
    (name, id): (&str, &[u8; 16]),
    wait: &Wait,
) -> Result<UnixDatagram, Stop> {
    fn bytes(label: &Option<([u8; RAW_LABEL], usize)>) -> Option<&[u8]> {
        label.as_ref().and_then(|(bytes, used)| bytes.get(..*used))
    }
    let mut text = [0; WRITE_BYTES];
    let record = Record {
        id: *id,
        disk: name,
        sequence: disk.sequence(),
        bytes: disk.bytes,
        model: bytes(&shown.model),
        serial: bytes(&shown.serial),
        holds: &shown.holds,
    };
    let record = td_alloc::format_into(&mut text, format_args!("{record}"))
        .map_err(|_| Stop::System("the write's record", io::ErrorKind::InvalidData.into()))?;
    let open = || {
        // The directory keeps others out also before the mode is set.
        td_fs::check_private_dir(wait.dir())?;
        let listener = UnixDatagram::bind(&wait.socket)?;
        fs::set_permissions(&wait.socket, fs::Permissions::from_mode(0o600))?;
        listener.set_nonblocking(true)?;
        fs::OpenOptions::new()
            .write(true)
            .open(&wait.record)?
            .write_all(record.as_bytes())?;
        Ok(listener)
    };
    open().map_err(|e| Stop::System("the write's record", e))
}

/// Wait for root's approval as long as the caller does; what anyone else
/// sends is dropped. The approval is used up here, only for the disk that
/// was shown and only while its helper is there to take the answer.
fn approved(
    caller: &UnixStream,
    disk: &Disk,
    listener: &UnixDatagram,
    wait: &Wait,
) -> Result<(), Stop> {
    let system = |e| Stop::System("the write's approval", e);
    caller.set_read_timeout(Some(TICK)).map_err(system)?;
    let mut lines = Lines::default();
    let mut word = [0; APPROVAL.len() + 1];
    loop {
        match listener.recv_from(&mut word) {
            Ok((len, sender)) => {
                if word.get(..len) == Some(APPROVAL) && wait.is_roots(&sender) {
                    break;
                }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(system(error)),
        }
        disk.same()?;
        // The caller has nothing to say until the write begins.
        if !matches!(lines.next(caller), Ok(None)) {
            return Err(Stop::Caller);
        }
    }
    caller.set_read_timeout(None).map_err(system)?;
    let mut text = [0; WRITE_BYTES];
    let mut tell = |what: std::fmt::Arguments| {
        let text = td_alloc::format_into(&mut text, what).unwrap_or("error");
        listener.send_to(text.as_bytes(), &wait.approver)
    };
    let seen = disk
        .look()
        .and_then(|()| fs::symlink_metadata(&wait.record).map_err(system));
    if let Err(stop) = seen {
        let _ = tell(format_args!("error {stop}"));
        return Err(stop);
    }
    // A helper that stopped waiting has told the person of a failure.
    tell(format_args!("ok")).map_err(system)?;
    if wait.remove() {
        Ok(())
    } else {
        Err(system(io::ErrorKind::NotFound.into()))
    }
}

/// The root helper td-authd starts after the person's Enter: hand the
/// approval to the write that waits for it.
pub fn approve(dir: &Path, id: &str) -> Result<(), String> {
    let gone = |_: io::Error| told(format_args!("no such disk write waits"));
    let id = setting::write_id(id).ok_or_else(|| told(format_args!("{APPROVE} ID")))?;
    td_fs::check_private_dir(dir).map_err(gone)?;
    let wait = Wait::new(dir, &id);
    let approver = UnixDatagram::bind(&wait.approver).map_err(gone)?;
    let answer = (|| {
        approver.set_read_timeout(Some(ANSWER)).map_err(gone)?;
        approver.send_to(APPROVAL, &wait.socket).map_err(gone)?;
        let mut text = [0; WRITE_BYTES];
        let said = approver
            .recv(&mut text)
            .ok()
            .and_then(|len| std::str::from_utf8(text.get(..len)?).ok());
        match said {
            Some("ok") => Ok(()),
            Some(why) => Err(told(format_args!("{why}"))),
            None => Err(told(format_args!("the disk's writer did not answer"))),
        }
    })();
    let _ = fs::remove_file(&wait.approver);
    answer
}

/// The image's bytes and the zeros that filled its last block.
fn write(caller: &UnixStream, disk: &Disk) -> Result<(u64, usize), Ended> {
    let mut cleared = false;
    let written = (|| {
        let mut first = Blocks::new(STEP)?;
        let mut blocks = Blocks::new(STEP)?;
        let start = Disk::step(0, disk.bytes);
        disk.write(first.first(start), 0)?;
        disk.sync()?;
        cleared = true;
        let image = receive(caller, disk, &mut first, &mut blocks)?;
        cleared = false;
        disk.write(first.first(start), 0)?;
        disk.sync()?;
        compare(caller, disk, &image, &mut blocks)?;
        Ok((image.bytes, image.filled))
    })();
    written.map_err(|stop| {
        // An image whose table is there but which was not found whole is
        // taken away again.
        if !cleared {
            cleared = Blocks::new(STEP)
                .and_then(|zeros| disk.write(zeros.first(Disk::step(0, disk.bytes)), 0))
                .and_then(|()| disk.sync())
                .is_ok();
        }
        Ended { cleared, stop }
    })
}

struct Image {
    bytes: u64,
    filled: usize,
    digest: <Sha256 as Digest>::Output,
}

/// Write everything but the first `STEP`, which stays in `first`, and see
/// that the image is whole.
fn receive(
    caller: &UnixStream,
    disk: &Disk,
    first: &mut Blocks,
    blocks: &mut Blocks,
) -> Result<Image, Stop> {
    let mut pieces = Pieces::new(caller);
    let mut digest = Sha256::new();
    let head = pieces.fill(first.first_mut(STEP))?;
    digest.update(first.first(head));
    let (mut bytes, mut last) = (head as u64, head);
    while last == STEP {
        last = pieces.fill(blocks.first_mut(STEP))?;
        if last == 0 {
            break;
        }
        if disk.bytes.saturating_sub(bytes) < last as u64 {
            return Err(Stop::Long);
        }
        digest.update(blocks.first(last));
        let whole = last.next_multiple_of(disk.block);
        if let Some(rest) = blocks.first_mut(whole).get_mut(last..) {
            rest.fill(0);
        }
        disk.write(blocks.first(whole), bytes)?;
        bytes += last as u64;
    }
    if bytes == 0 || bytes > disk.bytes {
        return Err(if bytes == 0 { Stop::Caller } else { Stop::Long });
    }
    let end = Lines::default().next(caller).map_err(|_| Stop::Caller)?;
    let (total, whole) = match end.as_deref().and_then(|end| end.strip_prefix("end ")) {
        Some(end) => match end.strip_suffix(" whole") {
            Some(total) => (total, true),
            None => (end, false),
        },
        None => return Err(Stop::Caller),
    };
    if total.parse() != Ok(bytes) {
        return Err(Stop::Caller);
    }
    if !whole {
        if let Some(needs) = table_end(first.first(head)).filter(|end| *end > bytes) {
            return Err(Stop::Short(bytes, needs));
        }
    }
    disk.sync()?;
    let filled = bytes.next_multiple_of(disk.block as u64) - bytes;
    Ok(Image {
        bytes,
        filled: usize::try_from(filled).unwrap_or_default(),
        digest: digest.finalize(),
    })
}

/// Where an image with a GPT ends: past the second copy of its table, which
/// is its last block.
fn table_end(head: &[u8]) -> Option<u64> {
    // An image is made for one block size, whatever the disk's is.
    // A header names its own block, so other bytes hardly pass for one.
    for block in [512, 2048, 4096] {
        let header = head.get(block..).and_then(|rest| rest.get(..40));
        if let Some(header) = header.filter(|header| {
            header.starts_with(b"EFI PART") && header.get(24..32) == Some(&1u64.to_le_bytes())
        }) {
            let last = header.get(32..40)?.try_into().ok()?;
            return u64::from_le_bytes(last)
                .checked_add(1)?
                .checked_mul(block as u64);
        }
    }
    None
}

/// Read the image back from the disk and compare it with what came.
fn compare(
    caller: &UnixStream,
    disk: &Disk,
    image: &Image,
    blocks: &mut Blocks,
) -> Result<(), Stop> {
    let mut digest = Sha256::new();
    let mut pace = Pace::new();
    let mut at = 0;
    while at < image.bytes {
        if pace.due() {
            say(caller, format_args!("check {at}"))?;
        }
        let count = Disk::step(at, image.bytes);
        disk.read(blocks.first_mut(count.next_multiple_of(disk.block)), at)?;
        digest.update(blocks.first(count));
        at += count as u64;
    }
    disk.same()?;
    if digest.finalize() == image.digest {
        Ok(())
    } else {
        Err(Stop::Differs)
    }
}

/// The image the caller's half sends.
pub struct Source<R> {
    pub input: R,
    /// How much is left in it, where that is known.
    pub length: Option<u64>,
    /// How long the person says it is.
    pub size: Option<u64>,
}

/// A write that ended well.
#[derive(Debug, Eq, PartialEq)]
pub struct Written {
    pub bytes: u64,
    pub filled: u64,
    /// The kernel knows the new partitions.
    pub read: bool,
}

/// The caller's half: `source` over the disk `name`, once `consent` has
/// asked for the write by its ID and the person has said yes.
pub fn send(
    socket: &Path,
    name: &str,
    mut source: Source<impl Read>,
    consent: impl FnOnce(&str) -> io::Result<Child>,
    progress: &mut Progress,
) -> Result<Written, String> {
    let text = |stop: Stop| told(format_args!("{stop}"));
    // An image that does not come at all is not worth a question, and one
    // that ends in its first step has shown its length.
    let mut blocks = Blocks::new(STEP).map_err(text)?;
    let mut held = fill(&mut source.input, blocks.first_mut(STEP))?;
    if held == 0 {
        return Err(told(format_args!(
            "no image came on standard input; nothing was written"
        )));
    }
    let length = if held < STEP {
        Some(held as u64)
    } else {
        source.length
    };
    match (length, source.size) {
        (Some(length), Some(size)) if length != size => {
            return Err(told(format_args!(
                "the image has {length} bytes and not {size}; nothing was written"
            )))
        }
        (None, Some(size)) if size < held as u64 => {
            return Err(told(format_args!(
                "the image has more than {size} bytes; nothing was written"
            )))
        }
        _ => {}
    }
    let to = ask(socket, format_args!("write {name}"))?;
    let mut lines = Lines::default();
    let first = lines
        .next(&to)
        .ok()
        .flatten()
        .ok_or_else(|| connection_ended(name))?;
    let mut words = first
        .strip_prefix("ask ")
        .ok_or_else(|| refusal(name, &first))?
        .splitn(3, ' ');
    let (Some(id), Some(Ok(bytes)), Some(_)) = (
        words.next(),
        words.next().map(str::parse::<u64>),
        words.next(),
    ) else {
        return Err(refusal(name, &first));
    };
    if let Some(length) = length.or(source.size).filter(|length| *length > bytes) {
        return Err(told(format_args!(
            "the image has {length} bytes and {name} only {bytes}; nothing was written"
        )));
    }
    let asked = consent(id).map_err(|e| told(format_args!("ask for the write: {e}")))?;
    begun(&to, &mut lines, asked, name)?;

    // From here on only the child knows what is on the disk.
    let mut total = 0u64;
    let sent = loop {
        if held == 0 {
            break Ok(());
        }
        total += held as u64;
        if let Some(size) = source.size.filter(|size| total > *size) {
            break Err(Some(told(format_args!(
                "the image has more than {size} bytes"
            ))));
        }
        if piece(&to, blocks.first(held)).is_err() {
            // The child has said why, or is gone.
            break Err(None);
        }
        progress.show("sent", total, source.size.or(length));
        if held < STEP {
            break Ok(());
        }
        held = match fill(&mut source.input, blocks.first_mut(STEP)) {
            Ok(held) => held,
            Err(error) => break Err(Some(error)),
        };
    };
    let sent = sent.and_then(|()| match source.size {
        Some(size) if size != total => Err(Some(told(format_args!(
            "the image has {total} bytes and not {size}"
        )))),
        size => {
            let whole = if size.is_some() { " whole" } else { "" };
            let _ = piece(&to, &[]);
            let _ = say(&to, format_args!("end {total}{whole}"));
            Ok(())
        }
    });
    if let Err(Some(error)) = sent {
        let left = given_up(&to, &mut lines);
        return Err(told(format_args!("{error}. {left}")));
    }
    loop {
        let line = lines.next(&to).ok().flatten().unwrap_or_default();
        if let Some(at) = line.strip_prefix("check ").and_then(|at| at.parse().ok()) {
            progress.show("compared", at, Some(total));
            continue;
        }
        if let Some(done) = line.strip_prefix("done ") {
            let mut words = done.split(' ');
            let mut number = || words.next()?.parse::<u64>().ok();
            if let (Some(bytes), Some(filled)) = (number(), number()) {
                if bytes == total {
                    return Ok(Written {
                        bytes,
                        filled,
                        read: words.next() == Some("read"),
                    });
                }
            }
        }
        return Err(match line.strip_prefix("cut ") {
            Some(why) => told(format_args!("{name}: {why}. {AGAIN}")),
            None if line.is_empty() => told(format_args!("{}. {UNSURE}", connection_ended(name))),
            None => told(format_args!("{}. {UNSURE}", refusal(name, &line))),
        });
    }
}

const AGAIN: &str = "The disk has no partition table now and must be written again";
const UNSURE: &str = "What is on the disk now is not the image, and it must be written again";

/// What a write that began has left, when this side ends it: the child's
/// last word. Its end is waited for, as it has the disk until then.
fn given_up(to: &UnixStream, lines: &mut Lines) -> &'static str {
    let _ = to.shutdown(std::net::Shutdown::Write);
    let _ = to.set_read_timeout(None);
    let mut left = UNSURE;
    while let Ok(line) = lines.next(to) {
        if line.is_some_and(|line| line.starts_with("cut ")) {
            left = AGAIN;
        }
    }
    left
}

/// Wait until the write begins, which only its approval brings.
fn begun(to: &UnixStream, lines: &mut Lines, mut asked: Child, name: &str) -> Result<(), String> {
    let mut answered = false;
    let begun = loop {
        match to
            .set_read_timeout(Some(TICK))
            .and_then(|()| lines.next(to))
        {
            Ok(Some(line)) if line == "began" => break Ok(()),
            Ok(Some(line)) => {
                break Err(told(format_args!(
                    "{}; nothing was written",
                    refusal(name, &line)
                )))
            }
            Ok(None) => {}
            Err(_) => {
                break Err(told(format_args!(
                    "{}; nothing was written",
                    connection_ended(name)
                )))
            }
        }
        match asked.try_wait() {
            Ok(None) => {}
            Ok(Some(status)) if status.success() => answered = true,
            // A write that was approved all the same says so before the end.
            _ if answered => {}
            _ => {
                let _ = to.shutdown(std::net::Shutdown::Write);
                let _ = to.set_read_timeout(Some(ANSWER));
                let line = lines.next(to).ok().flatten();
                break Err(match line.as_deref() {
                    Some("began") => {
                        let left = given_up(to, lines);
                        told(format_args!("the approval failed. {left}"))
                    }
                    _ => told(format_args!("not approved; nothing was written")),
                });
            }
        }
    };
    if begun.is_err() {
        let _ = asked.kill();
    }
    let ended = to.set_read_timeout(None);
    // The authority's client ends with the approval's helper.
    let _ = asked.wait();
    begun.and(ended.map_err(|e| told(format_args!("{e}"))))
}

/// Fill `out` from the image, and less only at its end.
fn fill(input: &mut impl Read, out: &mut [u8]) -> Result<usize, String> {
    let mut used = 0;
    while let Some(rest) = out.get_mut(used..).filter(|rest| !rest.is_empty()) {
        match input.read(rest) {
            Ok(0) => break,
            Ok(read) => used += read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(told(format_args!("read the image: {error}"))),
        }
    }
    Ok(used)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::super::Watch;
    use super::*;

    /// "Written" is only said of bytes that the disk gave back.
    #[test]
    fn a_disk_that_gives_back_something_else_is_told() {
        let dir = td_fs::TempDir::new("td-disks-compare").unwrap();
        let node = dir.path().join("disk");
        let diskseq = dir.path().join("diskseq");
        fs::write(&diskseq, "7\n").unwrap();
        let mut bytes = Vec::new();
        bytes.resize(STEP + 4096, 7u8);
        fs::write(&node, &bytes).unwrap();
        let watch = Watch {
            node: node.clone(),
            diskseq,
            sequence: 7,
        };
        let disk = Disk::over(File::open(&node).unwrap(), 512, watch).unwrap();
        let (caller, _other) = UnixStream::pair().unwrap();
        let mut blocks = Blocks::new(STEP).unwrap();
        let image = Image {
            bytes: STEP as u64 + 1000,
            filled: 24,
            digest: Sha256::digest(bytes.get(..STEP + 1000).unwrap()),
        };
        compare(&caller, &disk, &image, &mut blocks).unwrap();
        *bytes.get_mut(STEP + 999).unwrap() = 8;
        fs::write(&node, &bytes).unwrap();
        assert!(matches!(
            compare(&caller, &disk, &image, &mut blocks),
            Err(Stop::Differs)
        ));
    }

    #[test]
    fn a_long_list_of_partitions_is_cut_to_the_prompts_row() {
        let mut holds = Holds::default();
        while !holds.full {
            holds.add("vfat CAMERA", false).unwrap();
        }
        assert_eq!(
            holds.text,
            "vfat CAMERA; vfat CAMERA; vfat CAMERA; vfat CAMERA; more"
        );
        assert!(setting::holds(&holds.text));
        // The longest label fits, and so does a last one that ends the row.
        let mut holds = Holds::default();
        holds.add(&"a".repeat(38), false).unwrap();
        holds.add(&"b".repeat(24), true).unwrap();
        assert_eq!(holds.text.len(), HOLDS_BYTES);
        assert!(!holds.full && setting::holds(&holds.text));
    }
}
