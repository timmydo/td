//! Immutable Git packs and reports keyed by SHA-256 in both Git object formats.
use super::*;
use crate::{advertise, bundle, copy_exact, exchange, hash, Transfer};
use std::fs;
use std::io::{Read, Seek};
use std::os::fd::AsRawFd;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::fs::FileExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use td_git::pack::{self, Workers};

/// The repository file a refused push is described in.
const REFUSALS: &str = "push-refusals.log";
// Past this size the log starts over, keeping one previous file.
const MAX_LOG: u64 = 1 << 20;

use room::Room;
use sending::Channel;

mod checkpoint;
mod generated;
mod past;
pub(crate) mod room;
mod segments;
mod sending;

fn verify_root(
    admission: &(impl Reservations + Sync),
    tip: td_git::Tip<'_>,
    bytes: &[u8],
    workers: &impl Workers,
    admit: fn(Room) -> Result<(), Failure>,
) -> Result<pack::SnapshotIndex, Failure> {
    let index = timed("verify-root", || {
        tip.snapshot_index_with(admission, bytes, hash, workers)
    })?;
    admit(Room::of(bytes.len() as u64, index.graph()))?;
    Ok(index)
}

/// None means a competing link won. Verify its bytes and sync the
/// directory before using that name. No other failure permits reuse.
pub(super) fn link_immutable(
    dir: &File,
    leaf: &str,
    write: impl FnOnce(&mut File) -> io::Result<()>,
    permit: impl FnOnce() -> io::Result<()>,
) -> io::Result<Option<td_fs::SyncTimes>> {
    let mut collision = false;
    let result = td_fs::replace_stream_strict(dir, leaf.as_ref(), 0o600, write, |stage, dest| {
        permit()?;
        timed("object-link", || {
            if let Err(e) = fs::hard_link(stage, dest) {
                collision = e.kind() == io::ErrorKind::AlreadyExists;
                return Err(e);
            }
            fs::remove_file(stage)
        })
    });
    match result {
        Err(_) if collision => Ok(None),
        other => other.map(Some),
    }
}

struct Hex<'a>(&'a [u8]);

impl std::fmt::Display for Hex<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for b in self.0 {
            write!(f, "{b:02x}")?;
        }
        Ok(())
    }
}

pub(super) struct Objects {
    packs: File,
    root: File,
}

pub(super) struct Installed {
    pub branch: (Id, Pack),
    pub index: Option<Vec<u8>>,
}

#[derive(Clone, Copy)]
enum Slot<'a> {
    Root(&'a [u8; 32]),
    Branch(&'a str),
    Past(&'a str),
    Unlanded(&'a str),
    Cuts(&'a [u8; 32]),
}

/// Where a snapshot's verified index is cached: a single pack by its
/// digest, a branch of several by the branch's name. A snapshot that has not
/// landed is no branch's, whatever name it goes by, so its slots are its own.
fn slot<'a>(base: &'a Head, name: &'a str, snapshot: &Snapshot) -> Slot<'a> {
    if snapshot.bodies.0.len() == 1 {
        Slot::Root(&base.digest)
    } else if base.unlanded {
        Slot::Unlanded(name)
    } else {
        Slot::Branch(name)
    }
}

// Whether this process rebuilds a missing index in the background
// rather than while its caller waits, and the bindings of the latest
// snapshots whose last such rebuild failed.
static DEFERRED: AtomicBool = AtomicBool::new(false);
static FAILED: std::sync::Mutex<[Option<[u8; 32]>; 8]> = std::sync::Mutex::new([None; 8]);

// How many index rebuilds this process runs or waits its turn for.
static REBUILDING: AtomicUsize = AtomicUsize::new(0);

/// Whether this process is rebuilding an index or waits for a rebuild,
/// which goes on where this process does not see it. Ending it then would
/// lose the work, and every later reader would start it again.
pub(crate) fn rebuilding() -> bool {
    REBUILDING.load(Ordering::Relaxed) > 0
}

struct Rebuilding;

impl Rebuilding {
    fn start() -> Self {
        REBUILDING.fetch_add(1, Ordering::Relaxed);
        Self
    }
}

impl Drop for Rebuilding {
    fn drop(&mut self) {
        REBUILDING.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Make every later read that misses the index cache start its rebuild
/// on another thread and fail with `Indexing` until it is published.
/// For a server whose gateway waits a bounded time for each response.
pub(crate) fn defer_rebuilds() {
    DEFERRED.store(true, Ordering::Relaxed);
}

/// Whether `head` is still the snapshot of branch `name`. A failed
/// lookup reads as no: publication is optional.
fn current(admission: &impl Reservations, head: &Head, name: &str) -> bool {
    let format = match head.id {
        Id::Sha1(_) => Format::Sha1,
        Id::Sha256(_) => Format::Sha256,
    };
    connect(|db| db.snapshot(|db| branch(admission, db, format, name)))
        .ok()
        .flatten()
        .is_some_and(|now| {
            now.id == head.id && now.digest == head.digest && now.parts == head.parts
        })
}

impl std::fmt::Display for Slot<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Root(digest) => write!(f, "verified-root-{}", Hex(*digest)),
            Self::Cuts(digest) => write!(f, "verified-cuts-{}", Hex(*digest)),
            Self::Unlanded(name) => {
                write!(f, "verified-on-{}", Hex(&Sha256::digest(name.as_bytes())))
            }
            Self::Past(name) => {
                write!(f, "verified-past-{}", Hex(&Sha256::digest(name.as_bytes())))
            }
            Self::Branch(name) => {
                write!(f, "verified-ref-{}", Hex(&Sha256::digest(name.as_bytes())))
            }
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct Pack {
    pub digest: [u8; 32],
    pub size: u64,
    pub extension: Option<Extension>,
    pub segment: Option<([u8; 32], u64)>,
}

#[derive(Clone, Copy)]
pub(super) struct Extension {
    pub root: [u8; 32],
    pub series: u64,
}

struct Bodies(Vec<io::Take<File>>);

pub(super) struct Snapshot {
    root: segments::Root,
    retained: [u8; 32],
    prefix: [u8; 12],
    bodies: Bodies,
    width: usize,
    binding: [u8; 32],
}

enum Boundary {
    Series(usize),
    Checkpoint(checkpoint::Cut),
}

impl Boundary {
    fn at(head: &Head, table: Option<&checkpoint::Table>, i: usize) -> io::Result<Self> {
        if i < head.bases.len() {
            Ok(Self::Series(i))
        } else {
            table
                .and_then(|table| table.cut(i - head.bases.len()))
                .map(Self::Checkpoint)
                .ok_or_else(invalid)
        }
    }
}

pub(super) struct Suffix<'a> {
    snapshot: Snapshot,
    head: &'a Head,
    tip: td_git::Tip<'a>,
    start: Boundary,
}

impl Suffix<'_> {
    /// Send `header`, then the suffix as a pack.
    pub(super) fn send(self, header: &[u8], out: &mut impl Write) -> Result<(), Failure> {
        self.send_with(header, sending::EMPTY, &mut Channel::plain(out))
    }

    // With the entries of `rest`, a pack without its trailer, at the end.
    fn send_with(
        self,
        header: &[u8],
        rest: &[u8],
        out: &mut Channel<impl Write>,
    ) -> Result<(), Failure> {
        let Self {
            mut snapshot,
            head,
            tip,
            start,
        } = self;
        // These checks read each file whole, with its header and trailer.
        let framing = (snapshot.prefix.len() + snapshot.width) as u64;
        let cut = match start {
            Boundary::Series(i) => {
                let total = snapshot.stored(head.parts.len().saturating_sub(i), framing);
                timed("verify-suffix", || {
                    out.check(total, |out| snapshot.verify_since(head, i, out))
                })?;
                snapshot.drop_through(i)?;
                None
            }
            Boundary::Checkpoint(cut) => {
                let total = snapshot.stored(head.parts.len().saturating_add(1), framing);
                timed("verify-checkpoint", || {
                    out.check(total, |out| snapshot.verify_checkpoint(head, out))
                })?;
                Some(cut)
            }
        };
        timed("send-suffix", || {
            snapshot.send_entries(tip, cut, header, rest, out)
        })
    }
}

// Include framing so a changed size or trailer cannot seed a new index.
fn bind(
    prev: &[u8; 32],
    digest: &[u8; 32],
    size: u64,
    prefix: &[u8; 12],
    trailer: &[u8],
) -> [u8; 32] {
    let mut sha = Sha256::new();
    sha.update(prev);
    sha.update(digest);
    sha.update(&size.to_be_bytes());
    sha.update(prefix);
    sha.update(trailer);
    sha.finalize()
}

fn bind_pack(prev: &[u8; 32], pack: &Pack, bytes: &[u8], width: usize) -> io::Result<[u8; 32]> {
    let start = bytes.len().checked_sub(width).ok_or_else(invalid)?;
    Ok(bind(
        prev,
        &pack.digest,
        pack.size,
        bytes.first_chunk().ok_or_else(invalid)?,
        bytes.get(start..).ok_or_else(invalid)?,
    ))
}

impl Snapshot {
    fn read_at(&self, offset: usize, out: &mut [u8]) -> Result<(), pack::Error> {
        self.read_entries(offset, out, false)
    }

    // The inflater may read ahead into a later file. Skip the intervening
    // trailers and headers, as a full transfer does.
    fn read_entries(
        &self,
        offset: usize,
        mut out: &mut [u8],
        ahead: bool,
    ) -> Result<(), pack::Error> {
        let start = self.prefix.len();
        let mut at = offset.checked_sub(start).ok_or(pack::Error::Read)?;
        for file in self.bodies.0.iter().rev() {
            let len = file.limit() as usize;
            if at < len {
                if !ahead && out.len() > len - at {
                    return Err(pack::Error::Read);
                }
                let (part, rest) = out
                    .split_at_mut_checked(out.len().min(len - at))
                    .ok_or(pack::Error::Read)?;
                file.get_ref()
                    .read_exact_at(part, (start + at) as u64)
                    .map_err(|_| pack::Error::Read)?;
                if rest.is_empty() {
                    return Ok(());
                }
                out = rest;
                at = 0;
                continue;
            }
            at -= len;
        }
        Err(pack::Error::Read)
    }

    fn check(
        &mut self,
        admission: &impl Reservations,
        head: &Head,
        tip: td_git::Tip<'_>,
        size: u64,
    ) -> Result<pack::SnapshotIndex, Failure> {
        timed("verify-files", || self.authenticate(head, tip.format()))?;
        Ok(timed("verify-snapshot", || {
            tip.time_bounded().snapshot_index_from(
                admission,
                (&self.prefix, size as usize),
                &|at, dst| self.read_entries(at, dst, true),
                hash,
            )
        })?)
    }

    /// The entry bytes of the newest `files` files, and `framing` more for
    /// each.
    fn stored(&self, files: usize, framing: u64) -> u64 {
        let files = self.bodies.0.iter().take(files);
        files.map(|f| f.limit().saturating_add(framing)).sum()
    }

    /// Check the parts after `base` whole; `out` gets what was read.
    fn verify_since(
        &mut self,
        head: &Head,
        base: usize,
        mut out: impl Write,
    ) -> Result<(), Failure> {
        if self.bodies.0.len() != self.root.packs().len() + head.parts.len()
            || head.parts.is_empty()
        {
            return Err(invalid().into());
        }
        let parts = head
            .parts
            .get(base..)
            .filter(|p| !p.is_empty())
            .ok_or_else(invalid)?;
        let files = self.bodies.0.get_mut(..parts.len()).ok_or_else(invalid)?;
        for (file, digest) in files.iter_mut().zip(parts.iter().rev()) {
            let size = usize::try_from(file.limit())
                .ok()
                .and_then(|n| n.checked_add(self.prefix.len() + self.width))
                .filter(|&n| n <= pack::MAX_SNAPSHOT)
                .ok_or_else(invalid)?;
            Objects::verify(file.get_mut(), digest, size, None, &mut out)?;
        }
        Ok(())
    }

    fn verify_checkpoint(&mut self, head: &Head, mut out: impl Write) -> Result<(), Failure> {
        if !head.parts.is_empty() {
            self.verify_since(head, 0, &mut out)?;
        }
        // Every cached cut is relative to the newest segment.
        let digest = self.root.packs().last().ok_or_else(invalid)?;
        self.bodies.0.truncate(head.parts.len() + 1);
        let file = self.bodies.0.last_mut().ok_or_else(invalid)?;
        let len = 12 + file.limit() as usize + self.width;
        Objects::verify(file.get_mut(), digest, len, None, &mut out)
    }

    // The files are in reverse order. Drop the root and all increments
    // covered by the acknowledged tip, keeping the pinned descriptors.
    fn drop_through(&mut self, base: usize) -> Result<(), Failure> {
        let files = &mut self.bodies.0;
        let keep = base
            .checked_add(self.root.packs().len())
            .and_then(|skip| files.len().checked_sub(skip))
            .filter(|&n| n != 0)
            .ok_or_else(invalid)?;
        files.truncate(keep);
        Ok(())
    }

    // Every file's entries, oldest first, each checked against its digest.
    fn write_entries(&mut self, head: &Head, mut out: impl Write) -> Result<(), Failure> {
        if self.bodies.0.len() != self.root.packs().len() + head.parts.len() {
            return Err(invalid().into());
        }
        let digests = self.root.packs().iter().chain(&head.parts);
        for (file, digest) in self.bodies.0.iter_mut().rev().zip(digests) {
            let length = file.limit() as usize;
            file.get_mut().rewind()?;
            Objects::verify(file.get_mut(), digest, length, Some(self.width), &mut out)?;
        }
        Ok(())
    }

    // Check each remaining segment and position it after its prefix.
    fn tally(
        &mut self,
        tip: td_git::Tip<'_>,
        cut: Option<checkpoint::Cut>,
    ) -> Result<(usize, u32), Failure> {
        let files = &mut self.bodies.0;
        // OFS distances stay local. REF bases can be in the omitted
        // closure, an earlier increment or the original input itself.
        let mut len = 12usize;
        let mut count = 0u32;
        let width = tip.format().width();
        for file in files.iter_mut() {
            len = len
                .checked_add(file.limit() as usize)
                .filter(|&n| n <= pack::MAX_SNAPSHOT - width)
                .ok_or_else(invalid)?;
            let mut prefix = [0; 12];
            file.get_mut().rewind()?;
            file.get_mut().read_exact(&mut prefix)?;
            if !tip.accepts_pack(&prefix, 12 + file.limit() + width as u64) {
                return Err(invalid().into());
            }
            let n = u32::from_be_bytes(*prefix.last_chunk().ok_or_else(invalid)?);
            count = count.checked_add(n).ok_or_else(invalid)?;
        }
        if let Some(cut) = cut {
            let skip = cut.offset.checked_sub(12).ok_or_else(invalid)?;
            let root = files.last_mut().ok_or_else(invalid)?;
            let left = root
                .limit()
                .checked_sub(u64::from(skip))
                .filter(|&n| n > 0)
                .ok_or_else(invalid)?;
            root.get_mut()
                .seek(io::SeekFrom::Start(u64::from(cut.offset)))?;
            root.set_limit(left);
            len = len.checked_sub(skip as usize).ok_or_else(invalid)?;
            count = count
                .checked_sub(cut.count)
                .filter(|&n| n > 0)
                .ok_or_else(invalid)?;
        }
        Ok((len, count))
    }
}

impl Read for Bodies {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        while let Some(file) = self.0.last_mut() {
            if file.limit() != 0 {
                let n = file.read(buf)?;
                if n == 0 && !buf.is_empty() {
                    return Err(io::ErrorKind::UnexpectedEof.into());
                }
                return Ok(n);
            }
            self.0.pop();
        }
        Ok(0)
    }
}

impl Objects {
    pub(super) fn external(&self) -> &File {
        &self.packs
    }

    pub fn open(path: &Path, store: &[u8; 16], create: bool) -> io::Result<Self> {
        let mkdir = |p: &Path| fs::DirBuilder::new().mode(0o700).create(p);
        if create {
            let parent = directory(
                path.parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .unwrap_or(Path::new(".")),
            )?;
            mkdir(path)?;
            parent.sync_all()?;
        }
        let root = directory(path)?;
        let mut buf = [0; 128];
        let path = Path::new(
            format_into(
                &mut buf,
                format_args!("/proc/self/fd/{}/objects-{}", root.as_raw_fd(), Hex(store)),
            )
            .map_err(|_| invalid())?,
        );
        if create {
            mkdir(path)?;
            root.sync_all()?;
        }
        if !path.symlink_metadata()?.is_dir() {
            return Err(invalid());
        }
        Ok(Self {
            packs: directory(path)?,
            root,
        })
    }

    fn read_index(
        &self,
        admission: &impl Reservations,
        slot: Slot<'_>,
        snapshot: &Snapshot,
    ) -> Result<pack::CachedIndex, Failure> {
        let digest = snapshot.binding;
        let (mut file, meta) = self.open_cache(slot)?;
        let count = u32::from_be_bytes(*snapshot.prefix.last_chunk().ok_or_else(invalid)?);
        if meta.len() > pack::SnapshotIndex::most(count as usize) as u64 {
            return Err(invalid().into());
        }
        let mut bytes =
            td_alloc::filled_vec(admission, meta.len() as usize, 0).map_err(pack::Error::from)?;
        file.read_exact(&mut bytes)?;
        crate::require_eof(file)?;
        Ok(pack::CachedIndex { digest, bytes })
    }

    fn open_cache(&self, slot: Slot<'_>) -> io::Result<(File, fs::Metadata)> {
        let mut buf = [0; 128];
        let path = Path::new(
            format_into(
                &mut buf,
                format_args!("/proc/self/fd/{}/{slot}", self.root.as_raw_fd()),
            )
            .map_err(|_| invalid())?,
        );
        td_fs::open_real_file(path, "verified index")
    }

    fn save_index(&self, slot: Slot<'_>, bytes: &[u8]) -> io::Result<()> {
        let mut buf = [0; 96];
        let leaf = format_into(&mut buf, format_args!("{slot}")).map_err(|_| invalid())?;
        td_fs::replace_cache(&self.root, leaf.as_ref(), bytes)
    }

    pub fn cache_branch(&self, name: &str, bytes: &[u8]) {
        let _ = self.save_index(Slot::Branch(name), bytes);
    }

    /// The raw bytes of every pack a snapshot names, for a diagnostic.
    pub(super) fn stored_size(&self, head: &Head) -> Result<u64, Failure> {
        let (first, length) = self.open_pack(&head.digest)?;
        let root = self.root_layout(&head.digest, &first, length)?;
        let mut total = 0u64;
        for digest in root.packs().iter().chain(&head.parts) {
            let (_, size) = self.open_pack(digest)?;
            total = total.saturating_add(size);
        }
        Ok(total)
    }

    /// Append one line to the repository's refusal log, starting it
    /// over once it passes MAX_LOG. Best effort: a refusal stands
    /// whether or not its line is written.
    pub(super) fn log_refusal(&self, line: &[u8]) {
        let mut buf = [0; 128];
        let fd = self.root.as_raw_fd();
        let Ok(path) = format_into(&mut buf, format_args!("/proc/self/fd/{fd}/{REFUSALS}")) else {
            return;
        };
        let path = Path::new(path);
        let mut old = [0; 128];
        let Ok(old) = format_into(&mut old, format_args!("/proc/self/fd/{fd}/{REFUSALS}.1")) else {
            return;
        };
        // Rotate under an exclusive lock on the open file. A writer that
        // opened the file another then rotated finds the path moved on
        // and opens the new one, so `.1` is only ever a full log.
        for _ in 0..3 {
            // Leave anything but a regular file alone.
            if fs::symlink_metadata(path).is_ok_and(|m| !m.is_file()) {
                return;
            }
            let mut options = fs::OpenOptions::new();
            // O_APPEND, so concurrent refusals add whole lines.
            fs::OpenOptions::append(&mut options, true);
            let Ok(mut file) = options.create(true).mode(0o600).open(path) else {
                return;
            };
            if file.lock().is_err() {
                return;
            }
            let Ok(opened) = file.metadata() else {
                return;
            };
            if !opened.is_file() {
                return;
            }
            // Gone or replaced: another writer rotated it meanwhile.
            let moved = match fs::symlink_metadata(path) {
                Ok(named) => opened.dev() != named.dev() || opened.ino() != named.ino(),
                Err(e) if e.kind() == io::ErrorKind::NotFound => true,
                Err(_) => return,
            };
            if moved {
                continue;
            }
            if opened.len() > MAX_LOG {
                if fs::rename(path, old).is_err() {
                    return;
                }
                continue;
            }
            let _ = file.write_all(line);
            return;
        }
    }

    fn open_pack(&self, digest: &[u8; 32]) -> Result<(File, u64), Failure> {
        let mut name = [0; 128];
        let path = Path::new(
            format_into(
                &mut name,
                format_args!("/proc/self/fd/{}/{}", self.packs.as_raw_fd(), Hex(digest)),
            )
            .map_err(|_| invalid())?,
        );
        let (file, meta) = td_fs::open_real_file(path, "pack")?;
        let size = meta.len();
        if size > pack::MAX_SNAPSHOT as u64 {
            return Err(pack::Error::Exceeds(pack::Bound::Snapshot).into());
        }
        Ok((file, size))
    }

    fn verified_size(&self, digest: &[u8; 32]) -> Result<u64, Failure> {
        let (mut file, size) = self.open_pack(digest)?;
        Self::verify(&mut file, digest, size as usize, None, &mut io::sink())?;
        Ok(size)
    }

    fn verify(
        file: &mut File,
        digest: &[u8; 32],
        length: usize,
        assembly: Option<usize>,
        out: &mut impl Write,
    ) -> Result<(), Failure> {
        let mut sha = Sha256::new();
        let mut buf = [0; 65536];
        let (start, end) = match assembly {
            Some(width) => (12, width),
            None => (0, 0),
        };
        let prefix = buf.get_mut(..start).ok_or_else(invalid)?;
        file.read_exact(prefix)?;
        sha.update(prefix);
        let mut left = length;
        while left > 0 {
            let n = left.min(buf.len());
            let bytes = buf.get_mut(..n).ok_or_else(invalid)?;
            file.read_exact(bytes)?;
            sha.update(bytes);
            crate::meter::read(n);
            out.write_all(bytes)?;
            left -= n;
        }
        let trailer = buf.get_mut(..end).ok_or_else(invalid)?;
        file.read_exact(trailer)?;
        sha.update(trailer);
        crate::require_eof(file)?;
        if sha.finalize() != *digest {
            return Err(pack::Error::Checksum.into());
        }
        Ok(())
    }

    // Keep every file pinned through negotiation or indexed lookups.
    fn pin(
        &self,
        admission: &impl Reservations,
        head: &Head,
        limit: usize,
    ) -> Result<(Snapshot, u64), Failure> {
        let width = head.id.as_bytes().len();
        let mut size = 12 + width;
        if size > limit {
            return Err(pack::Error::Exceeds(pack::Bound::Snapshot).into());
        }
        let (first, length) = self.open_pack(&head.digest)?;
        let root = self.root_layout(&head.digest, &first, length)?;
        let mut single = (root.packs().len() == 1).then_some((first, length));
        let mut files =
            td_alloc::with_capacity_in(admission, root.packs().len() + head.parts.len())
                .map_err(pack::Error::from)?;
        let mut binding = [0; 32];
        let mut count = 0u32;
        let mut prefix = [0; 12];
        let mut retained = [0; 32];
        for digest in root.packs().iter().chain(&head.parts) {
            let (file, raw) = match single.take() {
                Some(pair) => pair,
                None => self.open_pack(digest)?,
            };
            let n = (raw as usize)
                .checked_sub(12 + width)
                .filter(|&n| n != 0)
                .ok_or_else(invalid)?;
            size = size
                .checked_add(n)
                .filter(|&size| size <= limit)
                .ok_or(pack::Error::Exceeds(pack::Bound::Snapshot))?;
            file.read_exact_at(&mut prefix, 0)?;
            let mut buf = [0; 32];
            let trailer = buf.get_mut(..width).ok_or_else(invalid)?;
            file.read_exact_at(trailer, raw - width as u64)?;
            let entries = u32::from_be_bytes(*prefix.last_chunk().ok_or_else(invalid)?);
            if !matches!(prefix, [b'P', b'A', b'C', b'K', 0, 0, 0, 2 | 3, ..]) || entries == 0 {
                return Err(invalid().into());
            }
            count = count.checked_add(entries).ok_or_else(invalid)?;
            binding = bind(&binding, digest, raw, &prefix, trailer);
            if files.len() + 1 == root.keep() {
                retained = binding;
            }
            td_alloc::push_in(admission, &mut files, file.take(n as u64))
                .map_err(pack::Error::from)?;
        }
        if files.len() > 1 {
            prefix = *b"PACK\0\0\0\x02\0\0\0\0";
            prefix
                .last_chunk_mut::<4>()
                .ok_or_else(invalid)?
                .copy_from_slice(&count.to_be_bytes());
        }
        files.reverse();
        Ok((
            Snapshot {
                root,
                retained,
                prefix,
                binding,
                width,
                bodies: Bodies(files),
            },
            size as u64,
        ))
    }

    pub(super) fn checked_snapshot(
        &self,
        admission: &impl Reservations,
        head: &Head,
        tip: td_git::Tip<'_>,
    ) -> Result<Snapshot, Failure> {
        let (mut snapshot, size) = self.pin(admission, head, pack::MAX_SNAPSHOT)?;
        snapshot.check(admission, head, tip, size)?;
        Ok(snapshot)
    }

    #[cfg(test)]
    pub(super) fn load_snapshot(
        &self,
        admission: &impl Reservations,
        head: &Head,
        limit: usize,
    ) -> Result<Vec<u8>, Failure> {
        let (mut snapshot, size) = self.pin(admission, head, limit)?;
        Self::assemble(admission, head, &mut snapshot, size)
    }

    #[cfg(test)]
    fn authenticated_body(
        admission: &impl Reservations,
        head: &Head,
        snapshot: &mut Snapshot,
        size: u64,
    ) -> Result<Vec<u8>, Failure> {
        crate::meter::joined(size);
        let len = (size as usize)
            .checked_sub(snapshot.width)
            .ok_or_else(invalid)?;
        let mut bytes =
            td_alloc::filled_vec(admission, size as usize, 0).map_err(pack::Error::from)?;
        bytes.truncate(len);
        let mut out = bytes.as_mut_slice();
        out.write_all(&snapshot.prefix)?;
        snapshot.write_entries(head, &mut out)?;
        if !out.is_empty() {
            return Err(invalid().into());
        }
        Ok(bytes)
    }

    #[cfg(test)]
    fn assemble(
        admission: &impl Reservations,
        head: &Head,
        snapshot: &mut Snapshot,
        size: u64,
    ) -> Result<Vec<u8>, Failure> {
        if snapshot.bodies.0.len() == 1 {
            crate::meter::joined(size);
            let mut bytes =
                td_alloc::filled_vec(admission, size as usize, 0).map_err(pack::Error::from)?;
            let file = snapshot.bodies.0.first_mut().ok_or_else(invalid)?;
            Self::verify(
                file.get_mut(),
                &head.digest,
                size as usize,
                None,
                &mut bytes.as_mut_slice(),
            )?;
            return Ok(bytes);
        }
        let mut body = Self::authenticated_body(admission, head, snapshot, size)?;
        let trailer = hash(
            match head.id {
                Id::Sha1(_) => Format::Sha1,
                Id::Sha256(_) => Format::Sha256,
            },
            &body,
        );
        td_alloc::extend_from_slice_in(admission, &mut body, trailer.as_bytes())
            .map_err(pack::Error::from)?;
        Ok(body)
    }

    pub fn install(
        &self,
        admission: &(impl Reservations + Sync),
        source: &Path,
        format: Format,
        name: &str,
    ) -> Result<(Id, Pack), Failure> {
        let (file, meta) = td_fs::open_real_file(source, "bundle")?;
        let mut buf = [0; 512];
        let (tip, bytes) = bundle(admission, file, meta.len(), &mut buf)?;
        if tip.format() != format || tip.reference() != name {
            return Err(pack::Error::Tip.into());
        }
        // The operator chose this bundle; the per-entry caps still apply.
        self.install_pack(admission, tip.time_bounded(), &bytes, |_| Ok(()))
    }

    fn install_pack(
        &self,
        admission: &(impl Reservations + Sync),
        tip: td_git::Tip<'_>,
        bytes: &[u8],
        admit: fn(Room) -> Result<(), Failure>,
    ) -> Result<(Id, Pack), Failure> {
        let count = crate::workers::Threads.parallelism(bytes.len());
        if count > 1
            && bytes.len() <= pack::MAX_SNAPSHOT
            && bytes
                .first_chunk()
                .is_some_and(|prefix| tip.accepts_pack(prefix, bytes.len() as u64))
        {
            if let Some(result) = self.stage_root(admission, tip, bytes, count, admit) {
                return result;
            }
        }
        let index = verify_root(admission, tip, bytes, &crate::workers::Threads, admit)?;
        let stored = timed("store-root", || self.store_verified(tip, bytes))?;
        self.cache_root(admission, tip, bytes, index, stored)
    }

    fn stage_root(
        &self,
        admission: &(impl Reservations + Sync),
        tip: td_git::Tip<'_>,
        bytes: &[u8],
        count: usize,
        admit: fn(Room) -> Result<(), Failure>,
    ) -> Option<Result<(Id, Pack), Failure>> {
        let rejected = AtomicBool::new(false);
        std::thread::scope(|scope| {
            let worker = std::thread::Builder::new()
                .spawn_scoped(scope, || {
                    let result = verify_root(
                        admission,
                        tip,
                        bytes,
                        &crate::workers::BesideWriter(count),
                        admit,
                    );
                    if result.is_err() {
                        rejected.store(true, Ordering::Relaxed);
                    }
                    result
                })
                .ok()?;
            let mut pending = Some(worker);
            let mut checked = Err(Failure::from(pack::Error::Worker));
            let mut require = || {
                if let Some(worker) = pending.take() {
                    checked = timed("await-verification", || {
                        std::thread::ScopedJoinHandle::join(worker)
                            .unwrap_or(Err(Failure::from(pack::Error::Worker)))
                    });
                }
                checked.as_ref().map(|_| ()).map_err(|_| invalid())
            };
            let stored = timed("store-root", || {
                self.place(tip, bytes, Some(&rejected), &mut require)
            });
            // An existing pack or failed write can bypass the link callback.
            let _ = require();
            Some(checked.and_then(|index| self.cache_root(admission, tip, bytes, index, stored?)))
        })
    }

    fn cache_root(
        &self,
        admission: &impl Reservations,
        tip: td_git::Tip<'_>,
        bytes: &[u8],
        index: pack::SnapshotIndex,
        (id, pack): (Id, Pack),
    ) -> Result<(Id, Pack), Failure> {
        // Index publication is optional. The next advance can rebuild it.
        let binding = bind_pack(&[0; 32], &pack, bytes, tip.format().width())?;
        let bytes = timed("encode-index", || {
            index.encode(admission, &binding, Sha256::digest)
        })?;
        let _ = timed("cache-root", || {
            self.save_index(Slot::Root(&pack.digest), &bytes)
        });
        Ok((id, pack))
    }

    pub fn inspect<A: Reservations, T>(
        &self,
        admission: &A,
        head: &Head,
        tip: td_git::Tip<'_>,
        inspect: impl FnOnce(&mut pack::Reader<'_, A, fn(Format, &[u8]) -> Id>) -> Result<T, Failure>,
    ) -> Result<T, Failure> {
        self.inspect_by(admission, head, None, tip, inspect)
    }

    /// `inspect` by the index `known`, if it is this snapshot's.
    pub(super) fn inspect_by<A: Reservations, T>(
        &self,
        admission: &A,
        head: &Head,
        known: Option<&pack::CachedIndex>,
        tip: td_git::Tip<'_>,
        inspect: impl FnOnce(&mut pack::Reader<'_, A, fn(Format, &[u8]) -> Id>) -> Result<T, Failure>,
    ) -> Result<T, Failure> {
        let (snapshot, size) = timed("pin-inspect", || {
            self.pin(admission, head, pack::MAX_SNAPSHOT)
        })?;
        let hash: fn(Format, &[u8]) -> Id = hash;
        let prefix = snapshot.prefix;
        let read = |offset, dst: &mut [u8]| snapshot.read_at(offset, dst);
        if let Some(known) = known.filter(|k| k.digest == snapshot.binding) {
            if let Some(mut reader) = timed("indexed-reader", || {
                tip.indexed_reader(admission, &prefix, size as usize, known, &read, hash)
            })? {
                return inspect(&mut reader);
            }
        }
        let mut lock = None;
        loop {
            if let Some(cache) = self.cache(admission, head, tip.reference(), &snapshot)? {
                if let Some(mut reader) = timed("indexed-reader", || {
                    tip.indexed_reader(admission, &prefix, size as usize, &cache, &read, hash)
                })? {
                    // A nested inspect takes the lock again.
                    drop(lock);
                    if cache.outdated() {
                        self.renew(admission, head, tip, &snapshot);
                    }
                    return inspect(&mut reader);
                }
            }
            if lock.is_some() {
                break;
            }
            // Another rebuild may publish this index while this waits.
            lock = Some(self.rebuild_lock()?);
        }
        let lock = lock.ok_or_else(invalid)?;
        if DEFERRED.load(Ordering::Relaxed) {
            return Err(self.rebuild_later(admission, lock, head, tip, snapshot.binding));
        }
        let (cache, _) = self.rebuild(admission, head, tip)?;
        drop(lock);
        let mut reader = timed("indexed-reader", || {
            tip.indexed_reader(admission, &prefix, size as usize, &cache, &read, hash)
        })?
        .ok_or_else(invalid)?;
        inspect(&mut reader)
    }

    /// What a branch's snapshot takes of this machine.
    pub(super) fn room(
        &self,
        admission: &impl Reservations,
        head: &Head,
        tip: td_git::Tip<'_>,
    ) -> Result<Room, Failure> {
        let (_, bytes) = self.pin(admission, head, pack::MAX_SNAPSHOT)?;
        self.inspect(admission, head, tip, |reader| {
            let graph = reader.graph().ok_or_else(invalid)?;
            Ok(Room::of(bytes, graph))
        })
    }

    /// The repository's rebuild lock, once no other rebuild holds it. A
    /// process whose callers cannot wait (`defer_rebuilds`) does not
    /// wait: while another rebuild runs, its read fails with `Indexing`.
    fn rebuild_lock(&self) -> Result<File, Failure> {
        let mut buf = [0; 64];
        let fd = self.packs.as_raw_fd();
        let path =
            format_into(&mut buf, format_args!("/proc/self/fd/{fd}")).map_err(|_| invalid())?;
        // Its own open file description: the lock excludes other threads.
        let lock = File::open(path)?;
        if !DEFERRED.load(Ordering::Relaxed) {
            let _turn = Rebuilding::start();
            timed("await-rebuild", || lock.lock())?;
            return Ok(lock);
        }
        match lock.try_lock() {
            Ok(()) => Ok(lock),
            Err(fs::TryLockError::WouldBlock) => Err(Failure::Indexing),
            Err(fs::TryLockError::Error(e)) => Err(e.into()),
        }
    }

    /// Rebuild a missing index on another thread holding `lock` and log
    /// it. The read fails with `Indexing` meanwhile, or once with the
    /// failure after the last rebuild of this snapshot failed, so a
    /// broken one does not read as "indexing" forever.
    fn rebuild_later(
        &self,
        admission: &impl Reservations,
        lock: File,
        head: &Head,
        tip: td_git::Tip<'_>,
        binding: [u8; 32],
    ) -> Failure {
        let Ok(mut failed) = FAILED.lock() else {
            return invalid().into();
        };
        if let Some(entry) = failed.iter_mut().find(|entry| **entry == Some(binding)) {
            *entry = None;
            return io::Error::other("the last rebuild of this index failed").into();
        }
        drop(failed);
        match self.spawn_rebuild(admission, lock, head, tip, binding) {
            Ok(()) => Failure::Indexing,
            Err(e) => e,
        }
    }

    /// Replace an index in the previous format on another thread, in a
    /// process that lives long enough, while reads go on with it. Nothing
    /// waits for this, so it gives way to a rebuild that runs, and what
    /// failed here is not tried again while this process remembers it.
    fn renew(
        &self,
        admission: &impl Reservations,
        head: &Head,
        tip: td_git::Tip<'_>,
        snapshot: &Snapshot,
    ) {
        let binding = snapshot.binding;
        let failed = || {
            FAILED
                .lock()
                .map_or(true, |all| all.contains(&Some(binding)))
        };
        if !DEFERRED.load(Ordering::Relaxed) || failed() {
            return;
        }
        let Ok(lock) = self.rebuild_lock() else {
            return;
        };
        // One that just ended may have failed, or replaced it.
        if failed() {
            return;
        }
        if self.outdated(head, tip.reference(), snapshot) {
            let _ = self.spawn_rebuild(admission, lock, head, tip, binding);
        }
    }

    /// Whether a snapshot's stored index is in the previous format, by its
    /// first bytes, as the caller still holds the whole.
    fn outdated(&self, head: &Head, name: &str, snapshot: &Snapshot) -> bool {
        let mut start = [0; pack::CachedIndex::BINDING];
        self.open_cache(slot(head, name, snapshot))
            .and_then(|(mut file, _)| file.read_exact(&mut start))
            .is_ok_and(|()| pack::CachedIndex::outdated_for(&start, &snapshot.binding))
    }

    fn spawn_rebuild(
        &self,
        admission: &impl Reservations,
        lock: File,
        head: &Head,
        tip: td_git::Tip<'_>,
        binding: [u8; 32],
    ) -> Result<(), Failure> {
        let objects = Self {
            packs: self.packs.try_clone()?,
            root: self.root.try_clone()?,
        };
        let head = head.copy_in(admission)?;
        let format = tip.format();
        let (mut id, mut name) = (Vec::new(), Vec::new());
        td_alloc::extend_from_slice_in(admission, &mut id, tip.id().as_bytes())
            .and_then(|()| {
                td_alloc::extend_from_slice_in(admission, &mut name, tip.reference().as_bytes())
            })
            .map_err(pack::Error::from)?;
        let work = move || {
            let label = name.escape_ascii();
            let _ = writeln!(io::stderr(), "td-forge: indexing {label} in the background");
            let started = std::time::Instant::now();
            // As the deferring handler's own requests are, the work is
            // bounded by its kind and time, not admission.
            let admission = td_alloc::Alloc::UNLIMITED;
            let result = match (std::str::from_utf8(&id), std::str::from_utf8(&name)) {
                (Ok(id), Ok(name)) => match td_git::Tip::from_ref(format, id, name) {
                    // Publication is this rebuild's whole purpose.
                    Some(tip) => objects
                        .rebuild(&admission, &head, tip)
                        .and_then(|(_, saved)| Ok(saved?)),
                    None => Err(pack::Error::Tip.into()),
                },
                _ => Err(invalid().into()),
            };
            if let Ok(mut failed) = FAILED.lock() {
                failed.iter_mut().for_each(|entry| {
                    if *entry == Some(binding) {
                        *entry = None;
                    }
                });
                if result.is_err() {
                    // Fill a free entry, or displace the oldest.
                    let free = failed.iter().position(Option::is_none);
                    let free = free.unwrap_or(failed.len().saturating_sub(1));
                    if let Some(entries) = failed.get_mut(..=free) {
                        entries.rotate_right(1);
                    }
                    if let Some(first) = failed.first_mut() {
                        *first = Some(binding);
                    }
                }
            }
            let ms = started.elapsed().as_millis();
            let mut err = io::stderr().lock();
            let _ = match result {
                Ok(()) => writeln!(err, "td-forge: indexed {label} in {ms} ms"),
                Err(e) => {
                    let _ = write!(err, "td-forge: indexing {label} failed after {ms} ms: ");
                    crate::report(&e, &mut err)
                }
            };
            drop(err);
            drop(lock);
        };
        std::thread::Builder::new().spawn(work)?;
        Ok(())
    }

    /// Verify a stored snapshot completely and publish its index: always
    /// for a single pack, whose slot its digest names, and for a branch
    /// only while it is the branch's current snapshot and its slot is
    /// unchanged, so neither a read of an earlier revision nor one an
    /// advance overtook replaces the current index. That of an earlier
    /// main goes to the one slot for such. Returns the index
    /// and whether publication succeeded; skipping it is success.
    fn rebuild(
        &self,
        admission: &impl Reservations,
        head: &Head,
        tip: td_git::Tip<'_>,
    ) -> Result<(pack::CachedIndex, io::Result<()>), Failure> {
        let _running = Rebuilding::start();
        let (mut snapshot, size) = timed("pin-rebuild", || {
            self.pin(admission, head, pack::MAX_SNAPSHOT)
        })?;
        let slot = slot(head, tip.reference(), &snapshot);
        let before = self.slot_state(slot);
        let index = snapshot.check(admission, head, tip, size)?;
        let encoded = timed("encode-index", || {
            index.encode(admission, &snapshot.binding, Sha256::digest)
        })?;
        let current = match slot {
            Slot::Branch(name) => current(admission, head, name),
            _ => true,
        };
        let saved = if let (false, Slot::Branch(integrate::MAIN)) = (current, slot) {
            self.save_index(Slot::Past(integrate::MAIN), &encoded)
        } else if current && self.slot_state(slot) == before {
            timed("cache-rebuilt", || self.save_index(slot, &encoded))
        } else {
            Ok(())
        };
        let cache = pack::CachedIndex {
            digest: snapshot.binding,
            bytes: encoded,
        };
        Ok((cache, saved))
    }

    /// What identifies a slot's current file, if it has one.
    fn slot_state(&self, slot: Slot<'_>) -> Option<(u64, u64, i64, i64, u64)> {
        let mut buf = [0; 128];
        let fd = self.root.as_raw_fd();
        let path = format_into(&mut buf, format_args!("/proc/self/fd/{fd}/{slot}")).ok()?;
        let m = Path::new(path).symlink_metadata().ok()?;
        Some((m.dev(), m.ino(), m.mtime(), m.mtime_nsec(), m.len()))
    }

    fn cache(
        &self,
        admission: &impl Reservations,
        base: &Head,
        name: &str,
        snapshot: &Snapshot,
    ) -> Result<Option<pack::CachedIndex>, Failure> {
        match slot(base, name, snapshot) {
            // It may be a past state's, which was verified before.
            slot @ Slot::Branch(integrate::MAIN) => match self.stored(admission, slot, snapshot)? {
                None => self.stored(admission, Slot::Past(name), snapshot),
                found => Ok(found),
            },
            slot => self.stored(admission, slot, snapshot),
        }
    }

    /// The index in `slot`, if there is one and it is this snapshot's.
    fn stored(
        &self,
        admission: &impl Reservations,
        slot: Slot<'_>,
        snapshot: &Snapshot,
    ) -> Result<Option<pack::CachedIndex>, Failure> {
        match timed("read-index", || self.read_index(admission, slot, snapshot)) {
            Ok(index) => Ok(Some(index).filter(pack::CachedIndex::matches_binding)),
            Err(Failure::Io(_)) => Ok(None),
            Err(e) => Err(e),
        }
    }

    pub fn receive_pack(
        &self,
        admission: &(impl Reservations + Sync),
        base: Option<&Head>,
        base_ref: &str,
        tip: td_git::Tip<'_>,
        incoming: &[u8],
    ) -> Result<Installed, Failure> {
        let Some(base) = base else {
            return Ok(Installed {
                branch: self.install_pack(admission, tip, incoming, Room::initial)?,
                index: None,
            });
        };
        self.receive_on(admission, (base, base_ref, None), tip, incoming)
    }

    /// `receive_pack` onto a base and its name, by the index given with
    /// them, if it is the base's.
    pub(super) fn receive_on(
        &self,
        admission: &(impl Reservations + Sync),
        (base, base_ref, known): (&Head, &str, Option<&pack::CachedIndex>),
        tip: td_git::Tip<'_>,
        incoming: &[u8],
    ) -> Result<Installed, Failure> {
        self.stack_on(
            admission,
            base,
            base_ref,
            known,
            tip,
            incoming,
            base.parts.len() == MAX_INCREMENTS,
            Room::admit,
        )
    }

    /// Store a result that has not landed as one pack more than `base`, and
    /// cache its index. It takes any number of increments, since no branch
    /// gets them: a checkpoint would write main's packs anew.
    pub(super) fn put_unlanded(
        &self,
        admission: &(impl Reservations + Sync),
        base: &Head,
        base_ref: &str,
        tip: td_git::Tip<'_>,
        incoming: &[u8],
    ) -> Result<(Id, Pack), Failure> {
        // Main grows only when this lands, and is judged then.
        let any = |_| Ok(());
        let installed =
            self.stack_on(admission, base, base_ref, None, tip, incoming, false, any)?;
        if let Some(index) = installed.index {
            let _ = self.save_index(Slot::Unlanded(tip.reference()), &index);
        }
        Ok(installed.branch)
    }

    /// Read a result that has not landed, as `put_unlanded` would keep it,
    /// from `base` and the pack in memory. It stores nothing.
    pub(super) fn inspect_over<A: Reservations, T>(
        &self,
        admission: &A,
        (base, base_ref): (&Head, &str),
        tip: td_git::Tip<'_>,
        incoming: &[u8],
        inspect: impl FnOnce(&mut Reader<'_, A>) -> Result<T, Failure>,
    ) -> Result<T, Failure> {
        let timed_tip = tip.time_bounded();
        let update = timed_tip.increment(incoming, hash)?;
        let (snapshot, size) = self.pin(admission, base, update.base_limit())?;
        let size = size as usize;
        let read = |at: usize, dst: &mut [u8]| snapshot.read_at(at, dst);
        let header = (&snapshot.prefix, size);
        let index = match self.cache(admission, base, base_ref, &snapshot)? {
            Some(cache) => update.extend_index(admission, base.id, header, &cache, &read, hash)?,
            None => None,
        };
        // The caller has just read `base` by its index, so another snapshot's
        // took the slot since. Reading again puts it back.
        let index = index.ok_or(Failure::Indexing)?;
        // The index stays with this snapshot, so any name binds the two.
        let digest = snapshot.binding;
        let bytes = index.encode(admission, &digest, Sha256::digest)?;
        drop(index);
        let cache = pack::CachedIndex { digest, bytes };
        let entries = |prefix: &[u8; 12]| prefix.last_chunk().map(|n| u32::from_be_bytes(*n));
        let added = incoming.first_chunk().and_then(entries);
        let count = entries(&snapshot.prefix)
            .zip(added)
            .and_then(|(a, b)| a.checked_add(b))
            .ok_or_else(invalid)?;
        let mut prefix = *b"PACK\0\0\0\x02\0\0\0\0";
        *prefix.last_chunk_mut().ok_or_else(invalid)? = count.to_be_bytes();
        // The new entries follow the old ones, where those had a trailer.
        let end = size - snapshot.width;
        let read = |at: usize, dst: &mut [u8]| {
            let Some(at) = at.checked_sub(end) else {
                return snapshot.read_at(at, dst);
            };
            let from = incoming.get(prefix.len() + at..);
            let bytes = from.and_then(|b| b.get(..dst.len()));
            dst.copy_from_slice(bytes.ok_or(pack::Error::Read)?);
            Ok(())
        };
        let size = end + incoming.len() - prefix.len();
        let hash: fn(Format, &[u8]) -> Id = hash;
        let mut reader = tip
            .indexed_reader(admission, &prefix, size, &cache, &read, hash)?
            .ok_or_else(invalid)?;
        inspect(&mut reader)
    }

    #[allow(clippy::too_many_arguments)]
    fn stack_on(
        &self,
        admission: &(impl Reservations + Sync),
        base: &Head,
        base_ref: &str,
        known: Option<&pack::CachedIndex>,
        tip: td_git::Tip<'_>,
        incoming: &[u8],
        checkpoint: bool,
        admit: impl FnOnce(Room) -> Result<(), Failure>,
    ) -> Result<Installed, Failure> {
        // A rebuild verifies the stored base again; the incoming pack is
        // an advance, charged its own bounded budget regardless.
        let timed_tip = tip.time_bounded();
        let update = timed_tip.increment(incoming, hash)?;
        let (mut snapshot, size) = timed("pin-base", || {
            self.pin(admission, base, update.base_limit())
        })?;
        let mut lock = None;
        let mut known = known.filter(|k| k.digest == snapshot.binding);
        let index = loop {
            let stored;
            let cache = match known.take() {
                None => {
                    stored = self.cache(admission, base, base_ref, &snapshot)?;
                    stored.as_ref()
                }
                given => given,
            };
            let fast = match cache {
                Some(cache) => timed("extend-indexed", || {
                    update.extend_index(
                        admission,
                        base.id,
                        (&snapshot.prefix, size as usize),
                        cache,
                        &|at, dst| snapshot.read_at(at, dst),
                        hash,
                    )
                })?,
                None => None,
            };
            if let Some(index) = fast {
                break index;
            }
            // Only one rebuild at a time. Another reader may have
            // published the index meanwhile.
            if lock.is_none() {
                lock = Some(self.rebuild_lock()?);
                continue;
            }
            timed("authenticate-base", || {
                snapshot.authenticate(base, tip.format())
            })?;
            break timed("rebuild-index", || {
                update.rebuild_index_from(
                    admission,
                    base.id,
                    (&snapshot.prefix, size as usize),
                    &|at, dst| snapshot.read_entries(at, dst, true),
                    hash,
                )
            })?;
        };
        drop(lock);
        // Of two packs' headers and trailers a snapshot has one.
        let framing = 12 + snapshot.width as u64;
        let added = (incoming.len() as u64).saturating_sub(framing);
        admit(Room::of(size.saturating_add(added), index.graph()))?;
        if checkpoint {
            let (branch, binding) = timed("store-checkpoint", || {
                self.checkpoint(base, &mut snapshot, tip, incoming)
            })?;
            return Ok(Installed {
                branch,
                index: Some(index.encode(admission, &binding, Sha256::digest)?),
            });
        }
        let (id, mut pack) = timed("store-increment", || self.store_verified(tip, incoming))?;
        let binding = bind_pack(&snapshot.binding, &pack, incoming, snapshot.width)?;
        let encoded = timed("encode-index", || {
            index.encode(admission, &binding, Sha256::digest)
        })?;
        pack.extension = Some(Extension {
            root: base.digest,
            series: base.series,
        });
        Ok(Installed {
            branch: (id, pack),
            index: Some(encoded),
        })
    }

    fn store_verified(&self, tip: td_git::Tip<'_>, bytes: &[u8]) -> Result<(Id, Pack), Failure> {
        self.place(tip, bytes, None, || Ok(()))
    }

    fn place(
        &self,
        tip: td_git::Tip<'_>,
        bytes: &[u8],
        rejected: Option<&AtomicBool>,
        permit: impl FnOnce() -> io::Result<()>,
    ) -> Result<(Id, Pack), Failure> {
        let id = Id::from_hex(tip.format(), tip.id()).ok_or(pack::Error::Tip)?;
        let digest = timed("pack-digest", || Sha256::digest(bytes));
        // Best-effort cancellation only. Publication always waits for permit.
        let cancelled = || {
            if rejected.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
                return Err(invalid());
            }
            Ok(())
        };
        cancelled()?;
        let pack = Pack {
            digest,
            size: bytes.len() as u64,
            extension: None,
            segment: None,
        };
        match timed("pack-lookup", || self.verified_size(&digest)) {
            Ok(size) if size == pack.size => {
                timed("pack-directory-sync", || self.packs.sync_all())?;
                return Ok((id, pack));
            }
            Ok(_) => return Err(invalid().into()),
            Err(Failure::Io(e)) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        let mut buf = [0; 64];
        let leaf =
            format_into(&mut buf, format_args!("{}", Hex(&digest))).map_err(|_| invalid())?;
        let placed = link_immutable(
            &self.packs,
            leaf,
            |f| {
                timed("pack-write", || {
                    if rejected.is_none() {
                        return f.write_all(bytes);
                    }
                    for chunk in bytes.chunks(1 << 20) {
                        f.write_all(chunk)?;
                        cancelled()?;
                    }
                    Ok(())
                })
            },
            permit,
        )?;
        match placed {
            None => {
                if timed("pack-race-verify", || self.verified_size(&digest))? != bytes.len() as u64
                {
                    return Err(invalid().into());
                }
                timed("pack-directory-sync", || self.packs.sync_all())?;
            }
            Some(times) => {
                if *crate::TIMINGS {
                    crate::report_time("pack-file-sync", times.file);
                    crate::report_time("pack-directory-sync", times.directory);
                }
            }
        }
        Ok((id, pack))
    }

    pub(super) fn promote(
        &self,
        admission: &impl Reservations,
        head: &Head,
        tip: td_git::Tip<'_>,
        start: usize,
    ) -> Result<Option<Vec<u8>>, Failure> {
        let (mut snapshot, size) = self.pin(admission, head, pack::MAX_SNAPSHOT)?;
        if !tip.accepts_pack(&snapshot.prefix, size) {
            return Err(invalid().into());
        }
        snapshot.verify_since(head, start, io::sink())?;
        self.bound_index(admission, head, tip, &snapshot)
    }

    /// The branch's cached index, for a ref that adopts its exact packs to
    /// store under its own name. None if there is none to store.
    pub(super) fn adopted_index(
        &self,
        admission: &impl Reservations,
        head: &Head,
        tip: td_git::Tip<'_>,
    ) -> Result<Option<Vec<u8>>, Failure> {
        let (snapshot, size) = self.pin(admission, head, pack::MAX_SNAPSHOT)?;
        if !tip.accepts_pack(&snapshot.prefix, size) {
            return Err(invalid().into());
        }
        let index = self.bound_index(admission, head, tip, &snapshot)?;
        if snapshot.bodies.0.len() > 1 {
            return Ok(index);
        }
        // A single pack has one index for every ref on it, main too.
        if let Some(bytes) = index {
            let _ = self.save_index(Slot::Root(&head.digest), &bytes);
        }
        Ok(None)
    }

    /// Store `head`'s closure as one standalone pack: its root's seed as
    /// stored, then every other object as a landing writes it. Returns
    /// the pack and the bytes it replaces, or None when the snapshot
    /// already is one pack. The pack is durable and verified on return;
    /// nothing references it yet.
    pub(super) fn repack(
        &self,
        admission: &(impl Reservations + Sync),
        head: &Head,
        tip: td_git::Tip<'_>,
    ) -> Result<Option<(Pack, u64)>, Failure> {
        let (first, length) = self.open_pack(&head.digest)?;
        let root = self.root_layout(&head.digest, &first, length)?;
        drop(first);
        if root.packs().len() == 1 && head.parts.is_empty() {
            return Ok(None);
        }
        let replaced = self.stored_size(head)?;
        let seed = root.packs().first().ok_or_else(invalid)?;
        // A result as large as what it replaces is not stored, so it may
        // hold less than that, nor more than a snapshot may: many packs
        // hold a few KiB of headers and trailers beyond theirs.
        let most = usize::try_from(replaced.saturating_sub(1))
            .map_err(|_| invalid())?
            .min(pack::MAX_SNAPSHOT);
        let width = tip.format().width();
        let (generated, index) = self.generated(
            tip.format(),
            |out| {
                self.inspect(admission, head, tip, |reader| {
                    let (mut file, size) = self.open_pack(seed)?;
                    let end = (size as usize).checked_sub(width).ok_or_else(invalid)?;
                    let count = checkpoint::entries(&file)?;
                    out.write_all(b"PACK\0\0\0\x02")?;
                    out.write_all(&count.to_be_bytes())?;
                    timed("read-seed", || {
                        Self::verify(
                            &mut file,
                            seed,
                            end.checked_sub(12).ok_or_else(invalid)?,
                            Some(width),
                            &mut *out,
                        )
                    })?;
                    let room = most.checked_sub(end + width).ok_or(Failure::NoGain)?;
                    let mut failure = None;
                    let added = timed("repack", || {
                        reader.repack_entries(end, room, |part| {
                            out.write_all(part).map_err(|error| {
                                failure = Some(error);
                                pack::Error::Read
                            })
                        })
                    });
                    if let Some(error) = failure {
                        return Err(error.into());
                    }
                    let added = match added {
                        Err(pack::Error::Exceeds(pack::Bound::Snapshot)) => {
                            return Err(Failure::NoGain)
                        }
                        result => result?,
                    };
                    let total = count.checked_add(added).ok_or_else(invalid)?;
                    out.write_all_at(&total.to_be_bytes(), 8)?;
                    Ok(())
                })
            },
            |source, generated| {
                Ok(tip.time_bounded().snapshot_index_from(
                    admission,
                    (&generated.prefix, generated.pack.size as usize),
                    &|at, dst| {
                        source
                            .read_exact_at(dst, at as u64)
                            .map_err(|_| pack::Error::Read)
                    },
                    hash,
                )?)
            },
        )?;
        let encoded = index.encode(admission, &generated.binding(&[0; 32]), Sha256::digest)?;
        let _ = self.save_index(Slot::Root(&generated.pack.digest), &encoded);
        Ok(Some((generated.pack, replaced)))
    }

    fn bound_index(
        &self,
        admission: &impl Reservations,
        head: &Head,
        tip: td_git::Tip<'_>,
        snapshot: &Snapshot,
    ) -> Result<Option<Vec<u8>>, Failure> {
        // A concurrent advance can replace the cache. Readers always
        // validate the binding and fall back to the immutable packs.
        let cache = self.cache(admission, head, tip.reference(), snapshot)?;
        Ok(timed("take-over-index", || {
            cache.and_then(|c| c.take_over(head.id, hash))
        }))
    }

    pub(super) fn suffix<'a>(
        &self,
        admission: &impl Reservations,
        head: &'a Head,
        tip: td_git::Tip<'a>,
        base: Id,
    ) -> Result<Option<Suffix<'a>>, Failure> {
        let (snapshot, size) = self.pin(admission, head, pack::MAX_SNAPSHOT)?;
        if !tip.accepts_pack(&snapshot.prefix, size) {
            return Err(invalid().into());
        }
        let start = if let Some(i) = head.bases.iter().position(|&id| id == base) {
            Boundary::Series(i)
        } else {
            let Ok(table) = self.read_cuts(head, &snapshot) else {
                return Ok(None);
            };
            let Some(i) = table.bases().iter().position(|&id| id == base) else {
                return Ok(None);
            };
            Boundary::at(head, Some(&table), i)?
        };
        Ok(Some(Suffix {
            snapshot,
            head,
            tip,
            start,
        }))
    }

    /// Negotiate after the advertisement and return what the client
    /// lacks of main, or None if it hung up before wanting anything.
    /// Haves are looked up in main's cached snapshot index, read through
    /// `pinned`; without one, only `bases`, the commits main stores a
    /// suffix since, and the tip are recognized, as reading the index
    /// back would authenticate every stored part.
    fn negotiate_main<A: Reservations>(
        &self,
        admission: &A,
        (head, tip, bases): (&Head, td_git::Tip<'_>, &[Id]),
        (pinned, size): (&Snapshot, u64),
        fetch: &mut td_git::Fetch<'_>,
        (mut input, mut out): (impl Read, impl Write),
    ) -> Result<Option<Main>, Failure> {
        match exchange(
            fetch,
            &mut input,
            &mut out,
            |_| Ok::<_, Failure>(false),
            true,
        )? {
            Transfer::Finish => return Ok(None),
            Transfer::Haves => {}
            Transfer::Send => return Err(invalid().into()),
        }
        let hash: fn(Format, &[u8]) -> Id = hash;
        let cache = self.cache(admission, head, tip.reference(), pinned)?;
        let read = |offset, dst: &mut [u8]| pinned.read_at(offset, dst);
        let mut reader = match &cache {
            Some(cache) => timed("indexed-reader", || {
                tip.indexed_reader(admission, &pinned.prefix, size as usize, cache, &read, hash)
            })?,
            None => None,
        };
        // A stored suffix is thin.
        let thin = fetch.thin();
        let mut common = Vec::new();
        let mut holds_tip = false;
        // The newest held boundary, tracked apart from the capped list:
        // the current series, then the older checkpoint cuts, each oldest
        // first.
        let mut boundary: Option<(usize, Id)> = None;
        let rank = |i: usize| (i < head.bases.len(), i);
        let transfer = exchange(
            fetch,
            &mut input,
            &mut out,
            |id| {
                let at = bases.iter().position(|&b| thin && b == id);
                let held = if id == head.id || at.is_some() {
                    true
                } else if let Some(reader) = reader.as_mut() {
                    reader.holds_commit(id)?
                } else {
                    false
                };
                holds_tip |= id == head.id;
                if let Some(i) = at.filter(|&i| boundary.is_none_or(|(j, _)| rank(i) > rank(j))) {
                    boundary = Some((i, id));
                }
                if held && common.len() < td_git::MAX_COMMON && !common.contains(&id) {
                    td_alloc::push_in(admission, &mut common, id).map_err(pack::Error::from)?;
                }
                Ok::<_, Failure>(held)
            },
            false,
        )?;
        if !matches!(transfer, Transfer::Send) {
            return Err(invalid().into());
        }
        Ok(Some(if holds_tip {
            Main::Held
        } else if common.is_empty() {
            Main::Whole
        } else if let Some(reader) = reader.as_mut() {
            select(reader, &common, boundary, thin)?
        } else {
            // Every common commit is a boundary; the newest's suffix
            // holds what the client lacks.
            boundary.map_or(Main::Whole, |(i, _)| Main::Since(i))
        }))
    }

    pub fn upload(
        &self,
        admission: &impl Reservations,
        name: &str,
        format: Format,
        head: &Head,
        input: impl Read,
        mut out: impl Write,
    ) -> Result<(), Failure> {
        let mut buf = [0; 64];
        let id = format_into(&mut buf, format_args!("{}", head.id)).map_err(|_| invalid())?;
        let tip = td_git::Tip::from_ref(format, id, name).ok_or_else(invalid)?;
        let (mut snapshot, size) = timed("pin-upload", || {
            self.pin(admission, head, pack::MAX_SNAPSHOT)
        })?;
        if !tip.accepts_pack(&snapshot.prefix, size) {
            return Err(invalid().into());
        }
        let checkpoint = self.read_cuts(head, &snapshot).ok();
        let bases = checkpoint
            .as_ref()
            .map_or(head.bases.as_slice(), |table| table.bases());
        advertise(tip, true, &mut out)?;
        let mut fetch = td_git::Fetch::negotiating(tip);
        let missing = self.negotiate_main(
            admission,
            (head, tip, bases),
            (&snapshot, size),
            &mut fetch,
            (input, &mut out),
        )?;
        let mut out = Channel::new(out, &fetch);
        match missing {
            None => return Ok(()),
            Some(Main::Missing(pack)) => out.write_all(&pack)?,
            Some(Main::Since(i)) => Suffix {
                snapshot,
                head,
                tip,
                start: Boundary::at(head, checkpoint.as_ref(), i)?,
            }
            .send_with(&[], sending::EMPTY, &mut out)?,
            // The tip itself is held: an empty pack.
            Some(Main::Held) => {
                let mut empty = Vec::new();
                pack::Writer::new(admission, &mut empty, 64)?.finish(format, &hash)?;
                out.write_all(&empty)?;
            }
            Some(Main::Whole) => timed("send-full", || {
                snapshot.send_whole(format, head, sending::EMPTY, &mut out)
            })?,
        }
        Ok(out.finish()?)
    }

    /// Offer main first, then each other ref. Main travels as what the
    /// client lacks of it, or whole; each other wanted ref adds the
    /// objects main lacks.
    pub fn upload_refs(
        &self,
        admission: &impl Reservations,
        format: Format,
        refs: &[Ref],
        input: impl Read,
        mut out: impl Write,
    ) -> Result<(), Failure> {
        let main = refs
            .first()
            .filter(|r| r.name == integrate::MAIN)
            .ok_or_else(invalid)?;
        let head = &main.head;
        let mut buf = [0; 64];
        let id = format_into(&mut buf, format_args!("{}", head.id)).map_err(|_| invalid())?;
        let tip = td_git::Tip::from_ref(format, id, integrate::MAIN).ok_or_else(invalid)?;
        let (mut snapshot, size) = timed("pin-upload", || {
            self.pin(admission, head, pack::MAX_SNAPSHOT)
        })?;
        if !tip.accepts_pack(&snapshot.prefix, size) {
            return Err(invalid().into());
        }
        let mut tips =
            td_alloc::with_capacity_in(admission, refs.len()).map_err(pack::Error::from)?;
        for r in refs {
            td_alloc::push_in(admission, &mut tips, r.head.id).map_err(pack::Error::from)?;
        }
        let checkpoint = self.read_cuts(head, &snapshot).ok();
        let bases = checkpoint
            .as_ref()
            .map_or(head.bases.as_slice(), |table| table.bases());
        advertise_refs(format, refs, &mut out)?;
        let mut fetch = td_git::Fetch::with_tips(format, &tips).ok_or(refs::Error::Limit)?;
        let part = self.negotiate_main(
            admission,
            (head, tip, bases),
            (&snapshot, size),
            &mut fetch,
            (input, &mut out),
        )?;
        // What is selected is built in memory. What is stored is sent from
        // its files, so only the branches' own objects join it here.
        let mut body = Vec::new();
        let stored = match part {
            None => return Ok(()),
            Some(Main::Missing(pack)) => {
                body = pack;
                let end = body.len().checked_sub(format.width()).ok_or_else(invalid)?;
                body.truncate(end);
                None
            }
            Some(part) => {
                td_alloc::extend_from_slice_in(admission, &mut body, sending::EMPTY)
                    .map_err(pack::Error::from)?;
                Some(part)
            }
        };
        let mut writer = pack::Writer::snapshot(admission, &mut body, pack::MAX_SNAPSHOT)?;
        let mut seen = pack::IdSet::default();
        let branches = refs
            .iter()
            .enumerate()
            .skip(1)
            .any(|(i, r)| fetch.wanted(i) && r.head.id != head.id);
        // Main is read again only to subtract it from wanted branches.
        if branches {
            self.inspect(admission, head, tip, |main| {
                let mut skip = |id| main.contains(id);
                for (i, r) in refs.iter().enumerate().skip(1) {
                    if !fetch.wanted(i) || r.head.id == head.id {
                        continue;
                    }
                    let mut buf = [0; 64];
                    let id = format_into(&mut buf, format_args!("{}", r.head.id))
                        .map_err(|_| invalid())?;
                    let tip = td_git::Tip::from_ref(format, id, &r.name).ok_or_else(invalid)?;
                    self.inspect(admission, &r.head, tip, |branch| {
                        Ok(branch.export_closure(&mut skip, &mut seen, &mut writer)?)
                    })?;
                }
                Ok(())
            })?;
        }
        writer.finish(format, &hash)?;
        let rest = body
            .len()
            .checked_sub(format.width())
            .and_then(|end| body.get(..end))
            .ok_or_else(invalid)?;
        let mut out = Channel::new(out, &fetch);
        match stored {
            Some(Main::Whole) => timed("send-full", || {
                snapshot.send_whole(format, head, rest, &mut out)
            })?,
            Some(Main::Since(i)) => Suffix {
                snapshot,
                head,
                tip,
                start: Boundary::at(head, checkpoint.as_ref(), i)?,
            }
            .send_with(&[], rest, &mut out)?,
            _ => out.write_all(&body)?,
        }
        Ok(out.finish()?)
    }
}

type MainReader<'a, A> = pack::Reader<'a, A, fn(Format, &[u8]) -> Id>;

/// What a client lacks of main after negotiation.
enum Main {
    /// It holds main's tip.
    Held,
    /// No commit in common, or too many missing: the whole snapshot.
    Whole,
    /// Exactly the stored suffix since this boundary.
    Since(usize),
    /// A complete pack of what it lacks.
    Missing(Vec<u8>),
}

// Past a work or size cap the whole snapshot still serves: it holds
// everything the client lacks.
fn capped<T>(r: Result<Option<T>, pack::Error>) -> Result<Option<T>, pack::Error> {
    match r {
        Err(pack::Error::Exceeds(_) | pack::Error::Limit) => Ok(None),
        r => r,
    }
}

// The newest held boundary's stored suffix serves when it is the only
// common commit or lacks no more commits than `common` does (exactly
// when it is among them, as every common commit is then its ancestor);
// and, cheaper than the whole, when a selection is past a cap.
fn select<A: Reservations>(
    reader: &mut MainReader<'_, A>,
    common: &[Id],
    boundary: Option<(usize, Id)>,
    thin: bool,
) -> Result<Main, pack::Error> {
    let fallback = boundary.map_or(Main::Whole, |(i, _)| Main::Since(i));
    if let Some((i, base)) = boundary {
        if common.len() == 1 {
            return Ok(Main::Since(i));
        }
        let Some(missing) = timed("count-missing", || capped(reader.count_missing(common)))? else {
            return Ok(fallback);
        };
        if capped(reader.count_missing(&[base]))?.is_some_and(|n| n <= missing) {
            return Ok(Main::Since(i));
        }
    }
    let mut pack = Vec::new();
    let sent = timed("export-missing", || {
        capped(reader.export_missing(common, thin, &mut pack))
    })?;
    Ok(sent.map_or(fallback, |_| Main::Missing(pack)))
}

// Main first, as HEAD too, then every other ref in table order.
fn advertise_refs(format: Format, refs: &[Ref], out: &mut impl Write) -> io::Result<()> {
    let mut buf = [0; 64];
    for (i, r) in refs.iter().enumerate() {
        let id = format_into(&mut buf, format_args!("{}", r.head.id)).map_err(|_| invalid())?;
        if i == 0 {
            crate::packet(
                out,
                &[
                    id,
                    " HEAD\0ofs-delta ",
                    td_git::NEGOTIATION,
                    " symref=HEAD:",
                    &r.name,
                    " object-format=",
                    format.name(),
                ],
            )?;
        }
        crate::packet(out, &[id, " ", &r.name])?;
    }
    out.write_all(b"0000")?;
    out.flush()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use td_alloc::Alloc;
    use td_fs::TempDir;

    #[test]
    fn a_session_sees_its_running_rebuilds() {
        assert!(!rebuilding());
        let first = Rebuilding::start();
        let second = Rebuilding::start();
        drop(first);
        assert!(rebuilding());
        drop(second);
        assert!(!rebuilding());
    }

    #[test]
    fn only_a_link_collision_allows_reuse() {
        let dir = TempDir::new("forge-link").unwrap();
        let parent = File::open(dir.path()).unwrap();
        let place = |bytes: &[u8]| {
            link_immutable(&parent, "object", |file| file.write_all(bytes), || Ok(()))
        };
        assert!(place(b"first").unwrap().is_some());
        assert!(place(b"second").unwrap().is_none());
        let revoked = link_immutable(
            &parent,
            "object",
            |file| file.write_all(b"third"),
            || Err(io::ErrorKind::AlreadyExists.into()),
        );
        assert_eq!(revoked.unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(dir.join("object")).unwrap(), b"first");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn refusals_append_rotate_once_and_skip_other_files() {
        let dir = TempDir::new("forge-refusals").unwrap();
        let repo = dir.join("repo");
        let objects = Objects::open(&repo, &[0; 16], true).unwrap();
        let log = repo.join(REFUSALS);
        objects.log_refusal(b"one\n");
        objects.log_refusal(b"two\n");
        assert_eq!(fs::read(&log).unwrap(), b"one\ntwo\n");
        assert_eq!(fs::metadata(&log).unwrap().mode() & 0o777, 0o600);
        let full = vec![b'x'; MAX_LOG as usize + 1];
        fs::write(&log, &full).unwrap();
        objects.log_refusal(b"three\n");
        assert_eq!(fs::read(&log).unwrap(), b"three\n");
        assert_eq!(fs::read(repo.join("push-refusals.log.1")).unwrap(), full);
        fs::remove_file(&log).unwrap();
        std::os::unix::fs::symlink("elsewhere", &log).unwrap();
        objects.log_refusal(b"four\n");
        assert!(!repo.join("elsewhere").exists());
    }

    #[test]
    fn staged_storage_error_then_success_and_reuse() {
        let dir = TempDir::new("forge-staged-store").unwrap();
        let repo = dir.join("repo");
        let objects = Objects::open(&repo, &[0; 16], true).unwrap();
        // git pack-objects --compression=0 for a commit and its empty tree.
        let raw = b"PACK\0\0\0\x02\0\0\0\x02\x9c\x05x\x01\x01\\\0\xa3\xff\
            tree 4b825dc642cb6eb9a060e54bf8d69288fbee4904\n\
            author T <a> 1 +0000\ncommitter T <a> 2 +0000\n\n\
            \xd5}\x19' x\x01\x01\0\0\xff\xff\0\0\0\x01\
            \xe96G\x025#G<= \xf6\xceb\xec\xdf\x15<\xecX\xdf";
        let tip = td_git::Tip::from_ref(
            Format::Sha1,
            "682da9b15829ca61668bd6ce0a542d21b001c4f2",
            "refs/heads/topic",
        )
        .unwrap();
        let admission = Alloc::UNLIMITED;
        let stage = || {
            objects
                .stage_root(&admission, tip, raw, 2, Room::admit)
                .unwrap()
        };
        let digest = Sha256::digest(raw);
        let packs = repo.join(format!("objects-{}", Hex(&[0; 16])));
        let file = packs.join(Hex(&digest).to_string());
        let cache = repo.join(format!("verified-root-{}", Hex(&digest)));
        assert!(matches!(
            objects.stage_root(&admission, tip, raw, 2, |room| Err(Failure::Full(room))),
            Some(Err(Failure::Full(_)))
        ));
        assert!(!file.exists() && !cache.exists());
        fs::write(&file, b"corrupt").unwrap();
        assert!(matches!(stage(), Err(Failure::Pack(pack::Error::Checksum))));
        assert!(!cache.exists());
        assert_eq!(fs::read(&file).unwrap(), b"corrupt");
        fs::remove_file(&file).unwrap();
        for _ in 0..2 {
            assert!(matches!(stage(), Ok((_, pack)) if pack.digest == digest));
            assert_eq!(fs::read_dir(&packs).unwrap().count(), 1);
            assert_eq!(fs::read(&file).unwrap(), raw);
            assert!(cache.is_file());
        }
    }

    #[test]
    fn staged_rejection_leaves_no_pack_and_preexisting_bytes_still_need_verification() {
        let dir = TempDir::new("forge-stage").unwrap();
        let repo = dir.join("repo");
        let objects = Objects::open(&repo, &[0; 16], true).unwrap();
        let raw = [b"PACK\0\0\0\x02\0\0\0\x01abcdefghi".as_slice(), &[0; 20]].concat();
        let tip = td_git::Tip::from_ref(
            Format::Sha1,
            "1111111111111111111111111111111111111111",
            "refs/heads/topic",
        )
        .unwrap();
        let admission = Alloc::UNLIMITED;
        let check = || {
            assert!(matches!(
                objects.stage_root(&admission, tip, &raw, 2, Room::admit),
                Some(Err(Failure::Pack(pack::Error::Checksum)))
            ));
            assert_eq!(fs::read_dir(&repo).unwrap().count(), 1);
        };
        check();
        let packs = repo.join(format!("objects-{}", Hex(&[0; 16])));
        assert_eq!(fs::read_dir(&packs).unwrap().count(), 0);
        let file = packs.join(Hex(&Sha256::digest(&raw)).to_string());
        fs::write(&file, &raw).unwrap();
        check();
        assert_eq!(fs::read_dir(&packs).unwrap().count(), 1);
        assert_eq!(fs::read(&file).unwrap(), raw);
    }

    #[test]
    fn suffix_checks_bounds_framing_and_short_reads() {
        let dir = TempDir::new("forge-suffix").unwrap();
        let path = dir.join("pack");
        let raw = [b"PACK\0\0\0\x02\0\0\0\x01abc".as_slice(), &[0; 20]].concat();
        fs::write(&path, &raw).unwrap();
        let tip = td_git::Tip::from_ref(
            Format::Sha1,
            "1111111111111111111111111111111111111111",
            "refs/heads/topic",
        )
        .unwrap();
        let make = |size| Snapshot {
            root: segments::Root::single([0; 32]),
            retained: [0; 32],
            prefix: [0; 12],
            bodies: Bodies(
                (0..3)
                    .map(|_| File::open(&path).unwrap().take(size))
                    .collect(),
            ),
            binding: [0; 32],
            width: 20,
        };
        let since = |mut snapshot: Snapshot, base, out: &mut Vec<u8>| {
            snapshot.drop_through(base)?;
            snapshot.send_entries(tip, None, b"header", sending::EMPTY, out)
        };
        let mut out = Vec::new();
        for i in [2, usize::MAX] {
            assert!(since(make(3), i, &mut out).is_err());
        }
        // Two files this long are past the snapshot limit.
        assert!(since(make(pack::MAX_SNAPSHOT as u64 / 2), 0, &mut out).is_err());
        assert!(out.is_empty());
        assert!(since(make(3), 1, &mut out).is_ok());
        assert_eq!(out, [b"header".as_slice(), &raw].concat());
        out.clear();
        assert!(since(make(3), 0, &mut out).is_ok());
        let mut joined = b"PACK\0\0\0\x02\0\0\0\x02abcabc".to_vec();
        joined.extend_from_slice(hash(Format::Sha1, &joined).as_bytes());
        assert_eq!(out, [b"header".as_slice(), &joined].concat());
        // A file cut short ends the pack before its trailer.
        out.clear();
        let pinned = make(3);
        fs::write(&path, raw.get(..13).unwrap()).unwrap();
        assert!(since(pinned, 0, &mut out).is_err());
        assert_eq!(out, b"headerPACK\0\0\0\x02\0\0\0\x02a");
        out.clear();
        fs::write(&path, [0; 35]).unwrap();
        for i in 0..2 {
            assert!(since(make(3), i, &mut out).is_err());
        }
        assert!(out.is_empty());
    }

    #[test]
    fn enforce_snapshot_size_digests_and_read_boundaries() {
        let dir = TempDir::new("forge-parts").unwrap();
        let objects = Objects {
            packs: File::open(dir.path()).unwrap(),
            root: File::open(dir.path()).unwrap(),
        };
        let header = b"PACK\0\0\0\x02\0\0\0\x01";
        let save = |body: &[u8]| {
            let raw = [header.as_slice(), body, &[0; 20]].concat();
            let digest = Sha256::digest(&raw);
            fs::write(dir.join(format!("{}", Hex(&digest))), raw).unwrap();
            digest
        };
        let mut expected = b"PACK\0\0\0\x02\0\0\0\x02base+more".to_vec();
        expected.extend_from_slice(hash(Format::Sha1, &expected).as_bytes());
        let size = expected.len();
        let mut head = Head {
            integrated: None,
            id: Id::Sha1([1; 20]),
            digest: save(b"base"),
            series: 1,
            parts: vec![save(b"+more")],
            bases: vec![Id::Sha1([2; 20])],
            unlanded: false,
        };
        let a = Alloc::UNLIMITED;
        assert!(matches!(
            objects.load_snapshot(&Alloc::new(0), &head, 31),
            Err(Failure::Pack(pack::Error::Exceeds(pack::Bound::Snapshot)))
        ));
        assert!(matches!(
            objects.pin(&Alloc::new(0), &head, size),
            Err(Failure::Pack(pack::Error::Allocation))
        ));
        assert!(matches!(
            objects.pin(&a, &head, size - 1),
            Err(Failure::Pack(pack::Error::Exceeds(pack::Bound::Snapshot)))
        ));
        let binding = objects.pin(&a, &head, size).ok().unwrap().0.binding;
        let tip = td_git::Tip::from_ref(
            Format::Sha1,
            "0101010101010101010101010101010101010101",
            "refs/heads/main",
        )
        .unwrap();
        assert!(matches!(
            objects.suffix(&a, &head, tip, Id::Sha1([3; 20])),
            Ok(None)
        ));
        assert!(matches!(
            objects.suffix(&a, &head, tip, Id::Sha1([2; 20])),
            Ok(Some(Suffix {
                start: Boundary::Series(0),
                ..
            }))
        ));
        head.parts.push(save(b"extra"));
        assert_ne!(
            binding,
            objects.pin(&a, &head, size + 5).ok().unwrap().0.binding
        );
        let _ = head.parts.pop();
        assert_eq!(
            objects.load_snapshot(&a, &head, size).ok().unwrap(),
            expected
        );
        assert!(matches!(
            objects.load_snapshot(&Alloc::new(1), &head, size),
            Err(Failure::Pack(pack::Error::Allocation))
        ));
        assert!(matches!(
            objects.load_snapshot(&Alloc::new(1), &head, size - 1),
            Err(Failure::Pack(pack::Error::Exceeds(pack::Bound::Snapshot)))
        ));
        let standalone = Head {
            integrated: None,
            id: head.id,
            digest: head.digest,
            series: 0,
            parts: Vec::new(),
            bases: Vec::new(),
            unlanded: false,
        };
        let raw = objects.load_snapshot(&a, &standalone, size).ok().unwrap();
        let (mut single, _) = objects.pin(&a, &standalone, size).ok().unwrap();
        assert_eq!(single.prefix, *header);
        let mut buf = [0; 4];
        single.read_at(12, &mut buf).unwrap();
        assert_eq!(&buf, b"base");
        for bad in [11, 13, 16, usize::MAX] {
            assert_eq!(single.read_at(bad, &mut buf), Err(pack::Error::Read));
        }
        assert!(single.verify_since(&head, 0, io::sink()).is_err());
        let (mut all, _) = objects.pin(&a, &head, size).ok().unwrap();
        assert_eq!(all.prefix, *expected.first_chunk::<12>().unwrap());
        all.read_entries(14, &mut buf, true).unwrap();
        assert_eq!(&buf, b"se+m");
        assert!(all.verify_since(&head, 1, io::sink()).is_err());
        assert!(all.verify_since(&head, 0, io::sink()).is_ok());
        assert_eq!(Sha256::digest(&raw), standalone.digest);
        let root = dir.join(format!("{}", Hex(&standalone.digest)));
        for (field, value) in [(0, 0), (7, 4), (11, 0)] {
            let mut bad = raw.clone();
            *bad.get_mut(field).unwrap() = value;
            fs::write(&root, bad).unwrap();
            assert!(objects.pin(&a, &head, size).is_err());
        }
        let mut changed = raw.clone();
        changed.get_mut(8..12).unwrap().fill(255);
        fs::write(&root, &changed).unwrap();
        assert!(objects.pin(&a, &head, size).is_err());
        changed
            .get_mut(8..12)
            .unwrap()
            .copy_from_slice(&2u32.to_be_bytes());
        fs::write(&root, changed).unwrap();
        assert_ne!(
            binding,
            objects.pin(&a, &head, size).ok().unwrap().0.binding
        );
        let mut damaged = raw.clone();
        *damaged.last_mut().unwrap() ^= 1;
        fs::write(&root, &damaged).unwrap();
        assert_ne!(
            binding,
            objects.pin(&a, &head, size).ok().unwrap().0.binding
        );
        for h in [&standalone, &head] {
            assert!(matches!(
                objects.load_snapshot(&a, h, size),
                Err(Failure::Pack(pack::Error::Checksum))
            ));
        }
        fs::write(&root, &raw).unwrap();
        let (mut reader, n) = objects.pin(&a, &head, size).ok().unwrap();
        assert_eq!(n, size as u64);
        reader.read_at(12, &mut buf).unwrap();
        assert_eq!(&buf, b"base");
        reader.read_at(17, &mut buf).unwrap();
        assert_eq!(&buf, b"more");
        for bad in [11, 13, 18, 21, usize::MAX] {
            assert_eq!(reader.read_at(bad, &mut buf), Err(pack::Error::Read));
        }
        fs::write(&root, []).unwrap();
        assert_eq!(reader.read_at(12, &mut buf), Err(pack::Error::Read));
        assert!(Objects::assemble(&a, &head, &mut reader, n).is_err());
    }
}
