//! A removable disk's whole contents, read and written raw for its owner,
//! who never holds the device (DESIGN.md, "Raw reading and writing").
//!
//! `media-serve` admits the request and starts one child for it, which has
//! the caller's connection as stdin. The child claims the disk, moves its
//! bytes in steps and holds the claim to the end. The caller's half runs in
//! the CLI.

pub mod read;
pub mod write;

use crate::probe;
use crate::setting::RAW_LABEL;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use td_alloc::Alloc;

// x86-64 Linux. On a block device O_EXCL claims the disk with all its
// partitions, and fails while anything has one mounted or claimed. O_DIRECT
// moves bytes past the page cache.
const O_EXCL: i32 = 0o200;
const O_DIRECT: i32 = 0o40000;
const O_NOFOLLOW: i32 = 0o400000;
const O_NONBLOCK: i32 = 0o4000;

/// The bytes moved at once: what a run holds in memory, whatever the disk's
/// size, and how often it looks whether the disk is still the same.
pub const STEP: usize = 1 << 20;
/// The largest logical block a disk may have here. `STEP` is a multiple.
const MAX_BLOCK: usize = 64 << 10;
/// A line of the protocol, its newline included.
const MAX_LINE: usize = 512;
/// How often a run says how far it is.
const REPORT: Duration = Duration::from_secs(1);

/// Why a run ended before its end.
#[derive(Debug)]
pub enum Stop {
    /// The caller's connection ended or broke the protocol.
    Caller,
    /// The disk is not the one the run began with.
    Exchanged,
    /// Someone else has the disk or a part of it.
    Held,
    /// The disk cannot be read past the page cache.
    Cached,
    /// The disk's switch or its kernel says that it is not to be written.
    Protected,
    /// The image goes on where the disk ends.
    Long,
    /// The image ends after this many bytes, and its own table says that it
    /// has so many.
    Short(u64, u64),
    /// What was read back is not what was written.
    Differs,
    /// The kernel refused a step on the disk, at this byte.
    Device(&'static str, u64, io::Error),
    /// Something other than the disk failed.
    System(&'static str, io::Error),
    Memory,
}

impl fmt::Display for Stop {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Caller => f.write_str("the caller went away"),
            Self::Exchanged => f.write_str("the disk was pulled out or exchanged"),
            Self::Held => f.write_str("the disk or a part of it is in use"),
            Self::Cached => f.write_str("the disk cannot be read past the system's cache"),
            Self::Protected => f.write_str("the disk is write-protected"),
            Self::Long => f.write_str("the image is longer than the disk"),
            Self::Short(came, needs) => write!(
                f,
                "the image ends early: {came} bytes came and its partition table is for {needs}"
            ),
            Self::Differs => f.write_str("the disk does not give back what was written to it"),
            Self::Device(what, at, error) => write!(f, "{what} at byte {at} failed: {error}"),
            Self::System(what, error) => write!(f, "{what}: {error}"),
            Self::Memory => f.write_str("out of memory"),
        }
    }
}

/// Memory the kernel moves disk blocks to and from: `len` bytes from an
/// address that is a multiple of every admitted block size.
pub struct Blocks {
    bytes: Vec<u8>,
    at: usize,
    len: usize,
}

impl Blocks {
    pub fn new(len: usize) -> Result<Self, Stop> {
        let whole = len.checked_add(MAX_BLOCK).ok_or(Stop::Memory)?;
        let bytes = td_alloc::filled_vec(&admission(), whole, 0u8).map_err(|_| Stop::Memory)?;
        let at = bytes.as_ptr().align_offset(MAX_BLOCK);
        if at > MAX_BLOCK {
            return Err(Stop::Memory);
        }
        Ok(Self { bytes, at, len })
    }

    /// The first `len` bytes.
    pub fn first(&self, len: usize) -> &[u8] {
        self.bytes
            .get(self.at..)
            .and_then(|rest| rest.get(..len.min(self.len)))
            .unwrap_or_default()
    }

    pub fn first_mut(&mut self, len: usize) -> &mut [u8] {
        let len = len.min(self.len);
        self.bytes
            .get_mut(self.at..)
            .and_then(|rest| rest.get_mut(..len))
            .unwrap_or_default()
    }
}

/// A whole disk this process has claimed, read and written past the page
/// cache.
pub struct Disk {
    pub file: File,
    pub bytes: u64,
    /// The logical block size, which every offset and length is a multiple of.
    pub block: usize,
    watch: Watch,
}

/// By what a disk is known to be still the same: a new disk under the same
/// name, or another card in the same reader, changes its sequence number.
pub struct Watch {
    /// The node, which makes the kernel look for an exchanged card when it
    /// is opened.
    pub node: PathBuf,
    /// The sysfs file with the number, and the number.
    pub diskseq: PathBuf,
    pub sequence: u64,
}

impl Disk {
    /// Claim the disk `name`, which must still be the one with `sequence`.
    pub fn claim(
        sys: &Path,
        dev: &Path,
        name: &str,
        sequence: u64,
        write: bool,
    ) -> Result<Self, Stop> {
        let entry = under(sys, name);
        let expected = attribute(&under(&entry, "dev"))
            .and_then(|text| probe::device_number(&text))
            .ok_or(Stop::Exchanged)?;
        let node = under(dev, name);
        let before = fs::symlink_metadata(&node).map_err(|e| Stop::System("the disk's node", e))?;
        if !probe::same(&before, expected) {
            return Err(Stop::Exchanged);
        }
        let file = OpenOptions::new()
            .read(true)
            .write(write)
            .custom_flags(O_EXCL | O_DIRECT | O_NOFOLLOW)
            .open(&node)
            .map_err(|error| match error.kind() {
                io::ErrorKind::ResourceBusy => Stop::Held,
                io::ErrorKind::ReadOnlyFilesystem => Stop::Protected,
                io::ErrorKind::InvalidInput => Stop::Cached,
                _ => Stop::System("open the disk", error),
            })?;
        let opened = file
            .metadata()
            .map_err(|e| Stop::System("the opened disk", e))?;
        if !probe::same(&opened, expected) || opened.ino() != before.ino() {
            return Err(Stop::Exchanged);
        }
        let block = attribute(&under(&entry, "queue/logical_block_size"))
            .and_then(|text| text.parse().ok())
            .ok_or(Stop::Exchanged)?;
        if write && attribute(&under(&entry, "ro")).as_deref() != Some("0") {
            return Err(Stop::Protected);
        }
        let watch = Watch {
            node,
            diskseq: under(&entry, "diskseq"),
            sequence,
        };
        Self::over(file, block, watch)
    }

    /// The disk behind an open file, once its first block was read past the
    /// cache: a run never begins on one that would answer from memory.
    pub fn over(file: File, block: usize, watch: Watch) -> Result<Self, Stop> {
        use std::io::{Seek, SeekFrom};
        let bytes = (&file)
            .seek(SeekFrom::End(0))
            .map_err(|e| Stop::System("the disk's size", e))?;
        if !(512..=MAX_BLOCK).contains(&block)
            || !block.is_power_of_two()
            || bytes == 0
            || !bytes.is_multiple_of(block as u64)
        {
            return Err(Stop::System(
                "the disk's size",
                io::ErrorKind::InvalidData.into(),
            ));
        }
        let disk = Self {
            file,
            bytes,
            block,
            watch,
        };
        let mut first = Blocks::new(block)?;
        match disk.read(first.first_mut(block), 0) {
            Err(Stop::Device(_, _, error)) if error.kind() == io::ErrorKind::InvalidInput => {
                Err(Stop::Cached)
            }
            done => done.map(|()| disk),
        }
    }

    /// Whether this is still the disk the run began with.
    pub fn same(&self) -> Result<(), Stop> {
        let now = attribute(&self.watch.diskseq).and_then(|text| text.parse().ok());
        if now == Some(self.watch.sequence) {
            Ok(())
        } else {
            Err(Stop::Exchanged)
        }
    }

    pub fn sequence(&self) -> u64 {
        self.watch.sequence
    }

    /// `same`, after the kernel looked for an exchanged card.
    pub fn look(&self) -> Result<(), Stop> {
        OpenOptions::new()
            .read(true)
            .custom_flags(O_NOFOLLOW | O_NONBLOCK)
            .open(&self.watch.node)
            .map_err(|_| Stop::Exchanged)?;
        self.same()
    }

    /// Whole blocks to `at`.
    pub fn write(&self, blocks: &[u8], at: u64) -> Result<(), Stop> {
        use std::os::unix::fs::FileExt;
        self.same()?;
        self.file.write_all_at(blocks, at).map_err(|error| {
            self.same()
                .err()
                .unwrap_or(Stop::Device("writing", at, error))
        })
    }

    /// Have the disk put away what it still holds in its own memory.
    pub fn sync(&self) -> Result<(), Stop> {
        self.file.sync_all().map_err(|error| {
            self.same()
                .err()
                .unwrap_or(Stop::System("finish writing to the disk", error))
        })
    }

    /// Whole blocks from `at`. A failure on a disk that has gone is told as
    /// that, whatever the kernel called it.
    pub fn read(&self, blocks: &mut [u8], at: u64) -> Result<(), Stop> {
        use std::os::unix::fs::FileExt;
        self.same()?;
        self.file.read_exact_at(blocks, at).map_err(|error| {
            self.same()
                .err()
                .unwrap_or(Stop::Device("reading", at, error))
        })
    }

    /// The bytes of the step at `at`, up to `end`.
    pub fn step(at: u64, end: u64) -> usize {
        usize::try_from(end.saturating_sub(at)).map_or(STEP, |left| left.min(STEP))
    }
}

/// A sysfs attribute's text, or none when it cannot be read.
pub fn attribute(path: &Path) -> Option<String> {
    let (bytes, used) = label(path)?;
    let text = core::str::from_utf8(bytes.get(..used)?).ok()?;
    td_alloc::string_in(&admission(), text).ok()
}

/// A sysfs attribute's bytes, whatever they are, cut to `RAW_LABEL` and
/// without the white space around them.
pub fn label(path: &Path) -> Option<([u8; RAW_LABEL], usize)> {
    let mut bytes = [0u8; RAW_LABEL];
    let mut used = 0;
    let mut file = File::open(path).ok()?;
    while let Some(rest) = bytes.get_mut(used..).filter(|rest| !rest.is_empty()) {
        match file.read(rest) {
            Ok(0) => break,
            Ok(read) => used += read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return None,
        }
    }
    let read = bytes.get(..used)?;
    let start = used - read.trim_ascii_start().len();
    let kept = read.trim_ascii().len();
    bytes.copy_within(start..start + kept, 0);
    Some((bytes, kept))
}

/// Bytes in marked pieces: each has its length ahead of it, and a zero says
/// that a line follows which ends them. So a connection that breaks is never
/// taken for the end.
pub struct Pieces<'a> {
    from: &'a UnixStream,
    left: usize,
    over: bool,
}

impl<'a> Pieces<'a> {
    pub fn new(from: &'a UnixStream) -> Self {
        Self {
            from,
            left: 0,
            over: false,
        }
    }

    /// Fill `out`, and less only where the pieces are over.
    pub fn fill(&mut self, out: &mut [u8]) -> Result<usize, Stop> {
        let mut used = 0;
        while !self.over && used < out.len() {
            if self.left == 0 {
                let mut length = [0; 4];
                self.from
                    .read_exact(&mut length)
                    .map_err(|_| Stop::Caller)?;
                self.left = u32::from_be_bytes(length) as usize;
                self.over = self.left == 0;
                continue;
            }
            let end = used + self.left.min(out.len() - used);
            let part = out.get_mut(used..end).ok_or(Stop::Caller)?;
            match self.from.read(part) {
                Ok(0) => return Err(Stop::Caller),
                Ok(read) => {
                    used += read;
                    self.left -= read;
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => return Err(Stop::Caller),
            }
        }
        Ok(used)
    }
}

/// One piece of at most `STEP` bytes; an empty one ends the pieces.
pub fn piece(mut to: &UnixStream, bytes: &[u8]) -> io::Result<()> {
    let length = u32::try_from(bytes.len()).map_err(|_| io::ErrorKind::InvalidInput)?;
    to.write_all(&length.to_be_bytes())?;
    to.write_all(bytes)
}

/// Say one line; text past `MAX_LINE` is a fault of this program.
pub fn say(mut to: &UnixStream, text: fmt::Arguments<'_>) -> Result<(), Stop> {
    let mut line = [0; MAX_LINE];
    let text = td_alloc::format_into(&mut line, format_args!("{text}\n"))
        .map_err(|_| Stop::System("a reply", io::ErrorKind::InvalidData.into()))?;
    to.write_all(text.as_bytes()).map_err(|_| Stop::Caller)
}

/// The next line, kept across a read timeout, which is `None`.
#[derive(Default)]
pub struct Lines {
    held: Vec<u8>,
}

impl Lines {
    /// A line without its newline. The end of the stream before one is
    /// `UnexpectedEof`. It reads byte by byte, so what follows the line stays
    /// in the stream; lines are few and short.
    pub fn next(&mut self, mut from: &UnixStream) -> io::Result<Option<String>> {
        let mut byte = [0];
        loop {
            match from.read(&mut byte) {
                Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Ok(_) if byte == *b"\n" => {
                    let line = std::mem::take(&mut self.held);
                    return String::from_utf8(line)
                        .map(Some)
                        .map_err(|_| io::ErrorKind::InvalidData.into());
                }
                Ok(_) if self.held.len() >= MAX_LINE => {
                    return Err(io::ErrorKind::InvalidData.into())
                }
                Ok(_) => td_alloc::extend_from_slice_in(&admission(), &mut self.held, &byte)
                    .map_err(|_| io::ErrorKind::OutOfMemory)?,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    return Ok(None)
                }
                Err(error) => return Err(error),
            }
        }
    }
}

/// When a run last said how far it is.
pub struct Pace(Option<Instant>);

impl Pace {
    pub fn new() -> Self {
        Self(None)
    }

    pub fn due(&mut self) -> bool {
        let due = self.0.is_none_or(|last| last.elapsed() >= REPORT);
        if due {
            self.0 = Some(Instant::now());
        }
        due
    }
}

impl Default for Pace {
    fn default() -> Self {
        Self::new()
    }
}

/// How far a run is, on standard error where a person watches it.
pub struct Progress {
    shown: bool,
    terminal: bool,
}

impl Progress {
    pub fn new() -> Self {
        use std::io::IsTerminal;
        Self {
            shown: false,
            terminal: io::stderr().is_terminal(),
        }
    }

    pub fn show(&mut self, what: &str, at: u64, of: Option<u64>) {
        if !self.terminal {
            return;
        }
        self.shown = true;
        let mib = |bytes: u64| bytes >> 20;
        let _ = match of {
            Some(of) => write!(io::stderr(), "\r{what} {} of {} MiB   ", mib(at), mib(of)),
            None => write!(io::stderr(), "\r{what} {} MiB   ", mib(at)),
        };
    }
}

impl Default for Progress {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for Progress {
    fn drop(&mut self) {
        if self.shown {
            let _ = writeln!(io::stderr());
        }
    }
}

/// A child's connection to the caller, which `media-serve` gave it as stdin.
/// A caller may be as slow as its other end is, so the request's deadlines
/// are lifted; one that goes away is noticed all the same.
pub fn connection() -> Result<UnixStream, String> {
    let open = || {
        let caller = UnixStream::from(io::stdin().as_fd().try_clone_to_owned()?);
        caller.set_nonblocking(false)?;
        caller.set_read_timeout(None)?;
        caller.set_write_timeout(None)?;
        Ok(caller)
    };
    open().map_err(|e: io::Error| told(format_args!("the caller's connection: {e}")))
}

/// What a run holds is fixed by `STEP`, not by a budget.
pub fn admission() -> Alloc {
    Alloc::UNLIMITED
}

/// An error's text; without memory for it, an empty one.
pub fn told(text: fmt::Arguments<'_>) -> String {
    td_alloc::format_in(&admission(), text).unwrap_or_default()
}

/// What a caller says of a child that is gone without a word.
pub fn connection_ended(name: &str) -> String {
    told(format_args!(
        "the service for {name} ended without an answer"
    ))
}

/// `name` in `dir`, one of the fixed directories here; without memory for
/// it, the empty path, which opens nothing.
pub fn under(dir: &Path, name: &str) -> PathBuf {
    told(format_args!("{}/{name}", dir.display())).into()
}

/// Begin a request to `media-serve` that ends in this process.
pub fn ask(socket: &Path, request: fmt::Arguments<'_>) -> Result<UnixStream, String> {
    let stream =
        UnixStream::connect(socket).map_err(|e| told(format_args!("{}: {e}", socket.display())))?;
    say(&stream, request).map_err(|e| told(format_args!("{e}")))?;
    Ok(stream)
}
