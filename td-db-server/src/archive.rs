//! The log archive's directories (DESIGN.md §17): their names, their
//! header, reading them, by the archiver, `verify-archive` and
//! point-in-time recovery, and pruning them. The archiver thread that
//! writes segments is the server's (`server::archiver`), and so is the
//! upload's copy of a blob (`Tee`); the formats are `td_db::archive`'s.
//!
//! ```text
//! DIR/STORE-EPOCH      one store epoch's archive: its id and epoch in hex
//!   archive            its header: the store, the epoch, where it starts
//!   seg-LSN            a segment, written whole: its first LSN in 16 hex
//!   blob-SHA256        a blob's bytes, written at its upload
//!   running            an archiver started and has not drained at a stop
//!   seg.tmp            a segment being written
//!   upload-SLOT.tmp    a blob being uploaded on connection slot SLOT
//!   archive.tmp        a header being replaced
//! ```
//!
//! Every file is made under a temporary name, synced, then renamed to
//! its name and the directory synced: a name never holds less than it
//! says, and a published segment never changes. Nothing else in the
//! directory is touched. The archiver holds the directory's lock while
//! it runs, and `prune-archive` takes it: one of them a directory.

use crate::audit::Hex;
use crate::file::FileError;
use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::path::Path;
use td_alloc::{Budget, BudgetVec};
use td_db::archive::{self, ArchiveHeader, Header, Item, Link, Place, Reader, Seal, SECTOR};
use td_db::blob::CHUNK;
use td_db::log::{EntryHeader, MAX_ENTRY};
use td_primitives::sha::{Digest, Sha256};

pub const HEADER: &[u8] = b"archive";
pub const HEADER_TMP: &[u8] = b"archive.tmp";
pub const SEG_TMP: &[u8] = b"seg.tmp";
pub const RUNNING: &[u8] = b"running";
/// The lock of the archive's history: a prune takes it alone, a
/// recovery shared. Made on demand, never truncated or renamed.
pub const PRUNE_LOCK: &[u8] = b"prune.lock";
const UPLOAD: &[u8] = b"upload-";
const TMP: &[u8] = b".tmp";
/// Segments a listing of the archive holds at most.
pub const SEGMENTS_MAX: usize = 1 << 20;
/// Distinct blobs the segments a prune keeps may link, at most.
pub const LINKS_MAX: usize = 1 << 20;
/// What reading an archive takes: the budget's own record, an entry's
/// buffer, a chunk's, and the listing of its segments, whose growth
/// holds the old storage beside the new: half again its most, and a
/// page to spare.
pub const READ_BUDGET: usize = Budget::metadata_bytes()
    + MAX_ENTRY
    + CHUNK as usize
    + SEGMENTS_MAX / 2 * 3 * std::mem::size_of::<u64>()
    + 4096;
/// What a prune takes besides: the blobs the kept segments link, the
/// same way.
pub const PRUNE_BUDGET: usize = READ_BUDGET + LINKS_MAX / 2 * 3 * 32;
const AT_MAX: usize = 1024;
const CHUNK_LEN: usize = CHUNK as usize;

/// A name in a directory, held without allocating.
#[derive(Clone, Copy)]
pub struct At {
    b: [u8; AT_MAX],
    n: usize,
}

/// Whether `p` is a path an archive directory may be named by: not
/// empty nor the root, no NUL, and no empty, `.` or `..` component past
/// a leading `/`, as `td_fs::SocketPath` holds a socket's. A trailing or
/// doubled slash is refused, since it would make `lstat` follow a link
/// the name ends in. The configuration's `archive` and every command's
/// directory are held to it.
pub fn plain_path(p: &Path) -> bool {
    let b = p.as_os_str().as_bytes();
    let rest = b.strip_prefix(b"/").unwrap_or(b);
    !rest.is_empty()
        && !b.contains(&0)
        && rest
            .split(|&c| c == b'/')
            .all(|c| !c.is_empty() && c != b"." && c != b"..")
}

/// Whether `p` may name the archive's `DIR`, in the configuration's
/// `archive` or to `archive-enable`: absolute, plain, at most
/// `config::DIR_MAX` bytes, and one word of the configuration
/// (`config::is_word`: UTF-8, no whitespace, control or `#`), so that
/// whatever an enable takes a server can be configured with and `Stats`
/// prints as one token, and every name under its epoch directories
/// fits an [`At`].
pub fn parent_path(p: &Path) -> bool {
    let b = p.as_os_str().as_bytes();
    b.starts_with(b"/")
        && b.len() <= crate::config::DIR_MAX
        && crate::config::is_word(b)
        && plain_path(p)
}

/// Refuse a directory not named by a plain path.
pub(crate) fn check_named(dir: &Path) -> Result<(), FileError> {
    if plain_path(dir) {
        Ok(())
    } else {
        Err(FileError::Archive(
            "a directory named by an empty path, the root, or one with a NUL or an empty, \
             `.` or `..` component",
        ))
    }
}

impl At {
    /// `name` and `suffix` in `dir`, or `dir` itself when both are
    /// empty: `None` unless `dir` is a plain path (so never the root)
    /// and the whole fits.
    pub(crate) fn of(dir: &Path, name: &[u8], suffix: &[u8]) -> Option<Self> {
        if !plain_path(dir) {
            return None;
        }
        let d = dir.as_os_str().as_bytes();
        let sep: &[u8] = if name.is_empty() && suffix.is_empty() {
            b""
        } else {
            b"/"
        };
        let mut a = At {
            b: [0; AT_MAX],
            n: 0,
        };
        for part in [d, sep, name, suffix] {
            let end = a.n.checked_add(part.len())?;
            a.b.get_mut(a.n..end)?.copy_from_slice(part);
            a.n = end;
        }
        Some(a)
    }

    pub fn path(&self) -> &Path {
        Path::new(std::ffi::OsStr::from_bytes(
            self.b.get(..self.n).unwrap_or_default(),
        ))
    }
}

fn at(dir: &Path, name: &[u8], suffix: &[u8]) -> Result<At, FileError> {
    check_named(dir)?;
    At::of(dir, name, suffix).ok_or(FileError::Archive("a path past 1 KiB"))
}

pub(crate) fn segment_at(dir: &Path, lsn: u64) -> Result<At, FileError> {
    at(dir, &archive::segment_name(lsn), b"")
}

pub(crate) fn blob_at(dir: &Path, id: &[u8; 32]) -> Result<At, FileError> {
    at(dir, &archive::blob_name(id), b"")
}

/// The archive directory of the store `store_id`'s epoch `epoch` under
/// the configured directory `parent`.
pub fn epoch_dir(parent: &Path, store_id: &[u8; 16], epoch: &[u8; 16]) -> Result<At, FileError> {
    at(parent, &archive::epoch_name(store_id, epoch), b"")
}

/// The one check of an archive directory, before anything in it is
/// read or written, by every command and the server: named by a plain
/// path, a directory and not a link, the server's user's, private.
/// `missing` says what a directory not there means.
pub(crate) fn check_dir(dir: &Path, missing: &'static str) -> Result<(), FileError> {
    check_named(dir)?;
    match td_fs::check_private_dir(dir) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Err(FileError::Archive(missing)),
        Err(e) => Err(FileError::Io("an archive directory", e)),
    }
}

/// The configured directory, `DIR`: named as a configuration names it
/// ([`parent_path`]), the server's alone, as its epoch directories are.
pub(crate) fn check_parent(dir: &Path) -> Result<(), FileError> {
    if !parent_path(dir) {
        return Err(FileError::Archive(
            "the archive's directory must be named by an absolute plain path of at most 512 bytes",
        ));
    }
    check_dir(dir, "the archive's directory is missing")
}

/// An epoch directory, `DIR/STOREID-EPOCH`.
pub(crate) fn check_epoch_dir(dir: &Path) -> Result<(), FileError> {
    check_dir(
        dir,
        "the store's epoch has no archive directory: archive-enable makes it",
    )
}

// The directory this thread synced last, for a test to read.
#[cfg(test)]
thread_local! {
    pub(crate) static LAST_SYNCED: std::cell::Cell<Option<At>> = const { std::cell::Cell::new(None) };
}

pub(crate) fn sync_dir(dir: &Path) -> Result<(), FileError> {
    #[cfg(test)]
    LAST_SYNCED.with(|s| s.set(At::of(dir, b"", b"")));
    File::open(dir)
        .and_then(|d| d.sync_all())
        .map_err(|e| FileError::Io("sync the archive's directory", e))
}

/// Take the directory's lock: the archiver's, a prune's. Held while the
/// file is.
pub(crate) fn lock_dir(dir: &Path) -> Result<File, FileError> {
    let held = File::open(dir).map_err(|e| FileError::Io("the archive's directory", e))?;
    crate::file::lock(&held).map_err(|e| match e {
        FileError::Locked => FileError::Archive("another process holds the archive"),
        e => e,
    })?;
    Ok(held)
}

/// The archive's `prune.lock` at `p`, opened read-only, if there is
/// one: a regular file of this user's, else refused as not one. A
/// failure to look at or open it is an I/O error, said as one.
pub(crate) fn open_history(p: &Path) -> Result<Option<File>, FileError> {
    const WHAT: &str = "the archive's prune.lock";
    let not_own = || FileError::Archive("the archive's prune.lock is not a file of this user's");
    let uid = crate::logical::own_uid()?;
    match std::fs::symlink_metadata(p) {
        Ok(m) if m.file_type().is_file() && m.uid() == uid => {}
        Ok(_) => return Err(not_own()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(FileError::Io(WHAT, e)),
    }
    let (f, m) = td_fs::open_real_file(p, WHAT).map_err(|e| FileError::Io(WHAT, e))?;
    if m.uid() != uid {
        return Err(not_own());
    }
    Ok(Some(f))
}

/// The archive's history lock in `dir` (DESIGN.md §17), taken shared by
/// a recovery or alone by a prune, `busy` its refusal while the other
/// holds it. Only a prune removes from an archive, so this, not the
/// directory's lock a server holds, keeps what a recovery reads there:
/// a recovery runs beside a server. The one there is opened as it is,
/// so an archive on read-only media that holds one is read; only when
/// there is none is it made, a file of this user's with no name but its
/// own (`O_EXCL`). It is never truncated or renamed, so every holder
/// locks one inode; anything else under its name is refused.
pub(crate) fn lock_history(
    dir: &Path,
    shared: bool,
    busy: &'static str,
) -> Result<File, FileError> {
    let p = at(dir, PRUNE_LOCK, b"")?;
    let f = match open_history(p.path())? {
        Some(f) => f,
        None => {
            match make(p.path(), "make the archive's prune.lock") {
                Ok(_) => {}
                Err(FileError::Io(_, e)) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e),
            }
            open_history(p.path())?.ok_or(FileError::Archive(
                "the archive's prune.lock went away as it was made",
            ))?
        }
    };
    let r = if shared {
        f.try_lock_shared()
    } else {
        f.try_lock()
    };
    match r {
        Ok(()) => Ok(f),
        Err(std::fs::TryLockError::WouldBlock) => Err(FileError::Archive(busy)),
        Err(std::fs::TryLockError::Error(e)) => {
            Err(FileError::Io("lock the archive's prune.lock", e))
        }
    }
}

/// Remove `path` if it is a regular file of this user's: a name of the
/// archive's own. Whether there was one.
pub(crate) fn remove_own(path: &Path) -> Result<bool, FileError> {
    let uid = crate::logical::own_uid()?;
    match std::fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_file() && m.uid() == uid => {
            std::fs::remove_file(path).map_err(|e| FileError::Io("remove", e))?;
            Ok(true)
        }
        Ok(_) => Ok(false),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(FileError::Io("look at a file to remove", e)),
    }
}

/// Whether anything is at `path`, not following a link: `NotFound` is
/// nothing there, and any other failure to look an I/O error, `what`.
pub(crate) fn present(path: &Path, what: &'static str) -> Result<bool, FileError> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(FileError::Io(what, e)),
    }
}

/// Open `path` read-only, a regular file and not a link.
pub(crate) fn open_real(path: &Path, what: &'static str) -> Result<(File, u64), FileError> {
    let (f, m) = td_fs::open_real_file(path, what).map_err(|e| FileError::Io(what, e))?;
    Ok((f, m.len()))
}

/// A new file at `path` to write: made, never an existing name nor a
/// link's (`O_EXCL`), and only this user's.
fn make(path: &Path, what: &'static str) -> Result<File, FileError> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| FileError::Io(what, e))
}

fn read_up_to(f: &mut File, buf: &mut [u8]) -> io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match f.read(buf.get_mut(n..).unwrap_or_default()) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}

/// The archive's header at `dir`: one sector that verifies, nothing
/// after it.
pub fn read_header(dir: &Path) -> Result<ArchiveHeader, FileError> {
    let p = at(dir, HEADER, b"")?;
    let (mut f, len) = match open_real(p.path(), "the archive's header") {
        Err(FileError::Io(_, e)) if e.kind() == io::ErrorKind::NotFound => {
            return Err(FileError::Archive("no header: not an archive"));
        }
        r => r?,
    };
    let mut b = [0u8; SECTOR];
    let n = read_up_to(&mut f, &mut b).map_err(|e| FileError::Io("the archive's header", e))?;
    if n != SECTOR || len != SECTOR as u64 {
        return Err(FileError::Archive("a header that is not one sector"));
    }
    ArchiveHeader::decode(&b).ok_or(FileError::Archive("a header that does not verify"))
}

/// Make `h` the archive's header at `dir`: written under `archive.tmp`,
/// synced, renamed over `archive`, the directory synced. A crash leaves
/// the old header or the new, whole.
pub(crate) fn write_header(dir: &Path, h: &ArchiveHeader) -> Result<(), FileError> {
    let tmp = at(dir, HEADER_TMP, b"")?;
    let name = at(dir, HEADER, b"")?;
    remove_own(tmp.path())?;
    let mut b = [0u8; SECTOR];
    h.encode(&mut b);
    let mut f = make(tmp.path(), "make the archive's header")?;
    let written = f
        .write_all(&b)
        .and_then(|()| f.sync_all())
        .map_err(|e| FileError::Io("write the archive's header", e))
        .and_then(|()| {
            std::fs::rename(tmp.path(), name.path())
                .map_err(|e| FileError::Io("rename the archive's header", e))
        });
    if written.is_err() {
        // Its temporary goes with the failure: the old header stands.
        let _ = remove_own(tmp.path());
    }
    written?;
    sync_dir(dir)
}

/// The archive's segments' first LSNs, in order.
pub(crate) fn list(dir: &Path, budget: &Budget) -> Result<BudgetVec<u64>, FileError> {
    let mut out = BudgetVec::new(budget).map_err(|_| FileError::Archive("memory"))?;
    let rd = std::fs::read_dir(dir).map_err(|e| FileError::Io("read the archive", e))?;
    for e in rd {
        let e = e.map_err(|e| FileError::Io("read the archive", e))?;
        if let Some(lsn) = archive::parse_segment_name(e.file_name().as_bytes()) {
            listed(&mut out, lsn)?;
        }
    }
    out.sort_unstable();
    Ok(out)
}

/// One more segment in a listing: `SEGMENTS_MAX` at most.
pub(crate) fn listed(out: &mut BudgetVec<u64>, lsn: u64) -> Result<(), FileError> {
    if out.len() >= SEGMENTS_MAX {
        return Err(FileError::Archive("more than 1048576 segments"));
    }
    out.try_push(lsn).map_err(|_| FileError::Archive("memory"))
}

/// What a segment held, read whole.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Segment {
    pub header: Header,
    pub seal: Seal,
}

/// What `read_segment` calls with each entry and its bytes.
pub(crate) type EachEntry<'x> = dyn FnMut(&EntryHeader, &[u8]) -> Result<(), FileError> + 'x;

/// Read the segment at `path` whole, into `buf`, at least an entry's
/// size: its header, which must be the segment `lsn` of the archive
/// `h` ([`owned`]) before any entry is read, then each entry and its
/// bytes to `f`, then its seal.
pub(crate) fn read_segment(
    path: &Path,
    buf: &mut [u8],
    (h, lsn): (&ArchiveHeader, u64),
    f: &mut EachEntry<'_>,
) -> Result<Segment, FileError> {
    read_segment_inner(path, buf, (h, lsn, None), None, f)
}

/// What a segment that does not begin where the one before it ends is
/// refused as, by a reader given that end.
pub(crate) const MISSING: &str =
    "a segment missing: one does not begin where the one before it ends";

/// [`read_segment`] checking a backup's place: `place` is given the
/// segment's header and then each entry before `f` is, and once it
/// finds the place not held, `f` is given no more. Given `follows`,
/// where the segment before it ended, a segment that does not begin
/// there is refused ([`MISSING`]) before any entry is given.
pub(crate) fn read_segment_placed(
    path: &Path,
    buf: &mut [u8],
    (h, lsn, follows): (&ArchiveHeader, u64, Option<Place>),
    place: &mut PlaceCheck,
    f: &mut EachEntry<'_>,
) -> Result<Segment, FileError> {
    read_segment_inner(path, buf, (h, lsn, follows), Some(place), f)
}

fn read_segment_inner(
    path: &Path,
    buf: &mut [u8],
    (h, lsn, follows): (&ArchiveHeader, u64, Option<Place>),
    mut place: Option<&mut PlaceCheck>,
    f: &mut EachEntry<'_>,
) -> Result<Segment, FileError> {
    let (file, _) = open_real(path, "a segment")?;
    let mut r = Reader::open(file, buf).map_err(FileError::Segment)?;
    let header = *r.header();
    owned(&header, h, lsn)?;
    if follows.is_some_and(|b| b != header.first) {
        return Err(FileError::Archive(MISSING));
    }
    if let Some(p) = place.as_deref_mut() {
        p.segment(&header);
    }
    loop {
        match r.next(buf).map_err(FileError::Segment)? {
            Item::Entry(h) => {
                if let Some(p) = place.as_deref_mut() {
                    p.entry(&h);
                    if p.broken() {
                        continue;
                    }
                }
                let entry = buf.get(..h.size()).unwrap_or_default();
                f(&h, entry)?;
            }
            Item::Sealed(seal) => return Ok(Segment { header, seal }),
        }
    }
}

/// A segment's header and seal alone, read from its first and last
/// sectors: where it begins and ends, as the archiver takes up its end.
/// The entries between are `verify-archive`'s to read.
pub(crate) fn segment_ends(path: &Path) -> Result<Segment, FileError> {
    let (f, len) = open_real(path, "a segment")?;
    let sector = SECTOR as u64;
    if len < 3 * sector || !len.is_multiple_of(sector) {
        return Err(FileError::Segment(archive::ArchiveError::Truncated));
    }
    let mut b = [0u8; SECTOR];
    f.read_exact_at(&mut b, 0)
        .map_err(|e| FileError::Io("read a segment", e))?;
    let (header, sum) =
        Header::decode(&b).ok_or(FileError::Segment(archive::ArchiveError::Header))?;
    f.read_exact_at(&mut b, len - sector)
        .map_err(|e| FileError::Io("read a segment", e))?;
    let seal = Seal::decode(&b)
        .filter(|s| s.ends(&header, sum, len))
        .ok_or(FileError::Segment(archive::ArchiveError::Malformed(
            "a seal that does not end its header's segment",
        )))?;
    Ok(Segment { header, seal })
}

/// The segment at `lsn` is the archive's: its header names its store
/// and epoch and the LSN its name says.
pub(crate) fn owned(seg: &Header, h: &ArchiveHeader, lsn: u64) -> Result<(), FileError> {
    if seg.store_id != h.store_id || seg.store_epoch != h.store_epoch {
        return Err(FileError::Archive(FOREIGN));
    }
    if seg.first.pos.lsn != lsn {
        return Err(FileError::Archive(MISNAMED));
    }
    Ok(())
}

#[cfg(test)]
thread_local! {
    // Blobs this thread's `check_blob` began on.
    pub(crate) static BLOBS_CHECKED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// What [`owned`] refuses.
const FOREIGN: &str = "a segment of another store or epoch";
const MISNAMED: &str = "a segment whose header is not its name's";

/// Where the archive at `dir`, its header `h`, ends: the last segment's
/// seal, its header checked, or the header's start when it holds none
/// from there. Found without a listing: the archiver's start allocates
/// nothing.
pub(crate) fn archive_end(dir: &Path, h: &ArchiveHeader) -> Result<Place, FileError> {
    let mut last: Option<u64> = None;
    let rd = std::fs::read_dir(dir).map_err(|e| FileError::Io("read the archive", e))?;
    for e in rd {
        let e = e.map_err(|e| FileError::Io("read the archive", e))?;
        if let Some(lsn) = archive::parse_segment_name(e.file_name().as_bytes()) {
            last = last.max(Some(lsn));
        }
    }
    match last {
        Some(lsn) if lsn >= h.start.pos.lsn => {
            let p = segment_at(dir, lsn)?;
            let s = segment_ends(p.path())?;
            owned(&s.header, h, lsn)?;
            Ok(s.seal.end)
        }
        _ => Ok(h.start),
    }
}

/// Check the archive's copy of the blob `link` names: its length, each
/// chunk's hash and the whole SHA-256. A finding to `line` when not.
pub(crate) fn check_blob(
    dir: &Path,
    link: &Link<'_>,
    chunk: &mut [u8],
    line: &mut dyn FnMut(fmt::Arguments<'_>) -> bool,
) -> Result<bool, FileError> {
    #[cfg(test)]
    BLOBS_CHECKED.with(|n| n.set(n.get() + 1));
    let p = blob_at(dir, link.id)?;
    let bad = |line: &mut dyn FnMut(fmt::Arguments<'_>) -> bool, what: &dyn fmt::Display| {
        line(format_args!("blob {}: {what}", Hex(link.id)));
        Ok(false)
    };
    // Whatever keeps a blob from reading is a finding against it, so the
    // segment that links it is still checked whole.
    let (mut f, len) = match open_real(p.path(), "a blob") {
        Ok(f) => f,
        Err(FileError::Io(_, e)) if e.kind() == io::ErrorKind::NotFound => {
            return bad(line, &"missing")
        }
        Err(e) => return bad(line, &e),
    };
    if len != link.length {
        return bad(line, &"not the length its link says");
    }
    let mut whole = Sha256::new();
    let mut c = 0usize;
    let mut left = len;
    while left > 0 {
        let k = usize::try_from(left.min(CHUNK)).unwrap_or(CHUNK_LEN);
        let piece = chunk
            .get_mut(..k)
            .ok_or(FileError::Archive("a chunk buffer"))?;
        match read_up_to(&mut f, piece) {
            Ok(n) if n == k => {}
            Ok(_) => return bad(line, &"shorter than its length"),
            Err(e) => return bad(line, &FileError::Io("read a blob", e)),
        }
        let want = link.hashes.get(c * 16..c * 16 + 16);
        if Sha256::digest(&*piece).get(..16) != want {
            return bad(line, &"a chunk other than its link's");
        }
        whole.update(&*piece);
        left -= k as u64;
        c += 1;
    }
    if whole.finalize() != *link.id {
        return bad(line, &"bytes other than its id's");
    }
    Ok(true)
}

/// Remove what a crash left of the archive's temporary names at `dir`:
/// a segment's, a header's and the uploads'. The archiver's, at start,
/// its lock held.
pub(crate) fn remove_temporaries(dir: &Path) -> Result<(), FileError> {
    remove_own(at(dir, SEG_TMP, b"")?.path())?;
    remove_own(at(dir, HEADER_TMP, b"")?.path())?;
    let rd = std::fs::read_dir(dir).map_err(|e| FileError::Io("read the archive", e))?;
    for e in rd {
        let e = e.map_err(|e| FileError::Io("read the archive", e))?;
        let name = e.file_name();
        let b = name.as_bytes();
        let upload = b
            .strip_prefix(UPLOAD)
            .and_then(|r| r.strip_suffix(TMP))
            .is_some_and(|n| !n.is_empty() && n.iter().all(u8::is_ascii_digit));
        if upload {
            remove_own(at(dir, b, b"")?.path())?;
        }
    }
    Ok(())
}

/// A blob's bytes on their way into the archive as its upload writes
/// them (DESIGN.md §11, §17): `upload-SLOT.tmp`, then, once the upload
/// has its ticket, synced, linked as `blob-SHA256` and its temporary
/// name removed, and the directory synced, all before the ticket is
/// answered. A good copy under that name is kept, never replaced, so
/// a recovery or verify reading it beside the server reads one inode;
/// only a damaged one is replaced. Dropped unfinished, its temporary
/// name is removed.
pub(crate) struct Tee {
    dir: At,
    tmp: At,
    file: Option<File>,
    /// The bytes written.
    len: u64,
    /// Published under the blob's name: its temporary is gone.
    published: bool,
}

impl Tee {
    /// Begin the copy for connection slot `slot` into `dir`.
    pub(crate) fn begin(dir: &At, slot: usize) -> Result<Self, FileError> {
        let mut name = [0u8; 40];
        let mut w = &mut name[..];
        write!(w, "upload-{slot}.tmp").map_err(|_| FileError::Archive("a slot's name"))?;
        let k = 40 - w.len();
        let tmp = at(dir.path(), name.get(..k).unwrap_or_default(), b"")?;
        remove_own(tmp.path())?;
        let file = make(tmp.path(), "make an upload's archive copy")?;
        Ok(Tee {
            dir: *dir,
            tmp,
            file: Some(file),
            len: 0,
            published: false,
        })
    }

    pub(crate) fn write(&mut self, data: &[u8]) -> Result<(), FileError> {
        let f = self
            .file
            .as_mut()
            .ok_or(FileError::Archive("an upload's copy ended"))?;
        f.write_all(data)
            .map_err(|e| FileError::Io("write an upload's archive copy", e))?;
        self.len = u64::try_from(data.len())
            .ok()
            .and_then(|n| self.len.checked_add(n))
            .ok_or(FileError::Archive("an upload's copy past 2^64 bytes"))?;
        Ok(())
    }

    /// Publish the copy as the blob `id`'s: its bytes the upload
    /// verified. A new name is a link (`EEXIST` never replaces one); a
    /// copy there already is read back, and kept when it is whole, or
    /// replaced by a rename when damaged, which a reader would refuse
    /// anyway. A failure before publication leaves no temporary: it is
    /// removed when the copy is dropped.
    pub(crate) fn finish(mut self, id: &[u8; 32]) -> Result<(), FileError> {
        let f = self
            .file
            .take()
            .ok_or(FileError::Archive("an upload's copy ended"))?;
        #[cfg(test)]
        if watched(&self.dir) && FAIL_TEE.swap(false, std::sync::atomic::Ordering::SeqCst) {
            return Err(FileError::Archive("an injected sync failure"));
        }
        f.sync_data()
            .map_err(|e| FileError::Io("sync an upload's archive copy", e))?;
        drop(f);
        let name = blob_at(self.dir.path(), id)?;
        let publish = |e| FileError::Io("publish an upload's archive copy", e);
        match std::fs::hard_link(self.tmp.path(), name.path()) {
            Ok(()) => {
                self.published = true;
                std::fs::remove_file(self.tmp.path()).map_err(publish)?;
            }
            // A copy there already, perhaps one an upload whose
            // directory sync failed left, or one beside it unsynced yet:
            // kept whole, its bytes synced, or replaced; either way the
            // directory is synced below before the ticket is answered.
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                if holds(name.path(), id, self.len)? {
                    self.published = true;
                    std::fs::remove_file(self.tmp.path()).map_err(publish)?;
                } else {
                    std::fs::rename(self.tmp.path(), name.path()).map_err(publish)?;
                    self.published = true;
                }
            }
            Err(e) => return Err(publish(e)),
        }
        sync_dir(self.dir.path())
    }
}

/// Whether `path` is a regular file of `len` bytes whose SHA-256 is
/// `id`: a whole copy of that blob, its bytes then synced, as a copy
/// the upload wrote is. One not there, or not a file, is not; one that
/// fails to read or sync is an error.
fn holds(path: &Path, id: &[u8; 32], len: u64) -> Result<bool, FileError> {
    match std::fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_file() && m.len() == len => {}
        Ok(_) => return Ok(false),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(FileError::Io("look at a blob's copy", e)),
    }
    let (mut f, n) = open_real(path, "a blob's copy")?;
    if n != len {
        return Ok(false);
    }
    let mut whole = Sha256::new();
    let mut buf = [0u8; 8192];
    loop {
        let k = read_up_to(&mut f, &mut buf).map_err(|e| FileError::Io("read a blob's copy", e))?;
        whole.update(buf.get(..k).unwrap_or_default());
        if k < buf.len() {
            break;
        }
    }
    if whole.finalize() != *id {
        return Ok(false);
    }
    f.sync_data()
        .map_err(|e| FileError::Io("sync a blob's copy", e))?;
    Ok(true)
}

impl Drop for Tee {
    fn drop(&mut self) {
        if !self.published {
            #[cfg(test)]
            tee_watched(&self.dir);
            let _ = remove_own(self.tmp.path());
        }
    }
}

/// Set by a test to an epoch directory: an unfinished copy dropped
/// there counts whether the directory's lock was held as it was.
#[cfg(test)]
pub(crate) static TEE_WATCH: std::sync::Mutex<Option<At>> = std::sync::Mutex::new(None);
/// Unfinished copies dropped in the watched directory, its lock held
/// and not.
#[cfg(test)]
pub(crate) static TEE_DROPS: [std::sync::atomic::AtomicUsize; 2] = [
    std::sync::atomic::AtomicUsize::new(0),
    std::sync::atomic::AtomicUsize::new(0),
];

/// Set once the watched directory's archiver begins its drain at a
/// stop; an unfinished copy dropped after it counts in `TEE_LATE`.
#[cfg(test)]
pub(crate) static TEE_DRAINED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
/// Unfinished copies in the watched directory dropped once its drain
/// has begun: from `drain`'s start, before the last segment, the
/// `running` mark's removal and the directory's sync.
#[cfg(test)]
pub(crate) static TEE_LATE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Whether `dir` is the epoch directory a test watches: the failure
/// hooks act there only, so a server another test runs never sees them.
#[cfg(test)]
pub(crate) fn watched(dir: &At) -> bool {
    TEE_WATCH
        .lock()
        .ok()
        .and_then(|w| *w)
        .is_some_and(|w| w.path() == dir.path())
}

/// The archiver at `dir` begins its drain.
#[cfg(test)]
pub(crate) fn draining(dir: &At) {
    if watched(dir) {
        TEE_DRAINED.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

#[cfg(test)]
fn tee_watched(dir: &At) {
    if watched(dir) {
        // A lock of its own taken is one no server held.
        let held = usize::from(lock_dir(dir.path()).is_err());
        if let Some(n) = TEE_DROPS.get(held) {
            n.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        if TEE_DRAINED.load(std::sync::atomic::Ordering::SeqCst) {
            TEE_LATE.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }
}

/// Set by a test to fail the next upload's publication into the archive
/// where its sync would.
#[cfg(test)]
pub(crate) static FAIL_TEE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// What `verify-archive` found.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ArchiveReport {
    pub segments: u64,
    pub entries: u64,
    pub links: u64,
    pub findings: u64,
    /// Where the archive ends.
    pub end: Place,
}

struct Name(u64);

impl fmt::Display for Name {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let n = archive::segment_name(self.0);
        f.write_str(std::str::from_utf8(&n).unwrap_or("?"))
    }
}

/// Verify the archive at `dir` whole (DESIGN.md §17): its header; each
/// segment from its start, its header, entries and seal, its store and
/// epoch the header's, each beginning where the one before ends, the
/// first at the start; and the copy of every blob an entry links. A
/// segment wholly before the start, which a prune that stopped left,
/// is said and not read. Each segment and finding to `line`; any
/// finding is `Findings`. Once `line` cannot write, nothing more is
/// read: the report is lost, `Verify(Gone)`.
pub fn verify_archive(
    dir: &Path,
    line: &mut dyn FnMut(fmt::Arguments<'_>) -> bool,
) -> Result<ArchiveReport, FileError> {
    let gone = std::cell::Cell::new(false);
    let mut said = |a: fmt::Arguments<'_>| {
        if !gone.get() && !line(a) {
            gone.set(true);
        }
        !gone.get()
    };
    let line: &mut dyn FnMut(fmt::Arguments<'_>) -> bool = &mut said;
    let lost = || FileError::Verify(crate::audit::VerifyError::Gone);
    check_epoch_dir(dir)?;
    let budget = Budget::new(READ_BUDGET).map_err(|_| FileError::Archive("memory"))?;
    let memory = |_| FileError::Archive("memory");
    let mut buf = BudgetVec::filled(&budget, MAX_ENTRY, 0u8).map_err(memory)?;
    let mut chunk = BudgetVec::filled(&budget, CHUNK_LEN, 0u8).map_err(memory)?;
    let h = read_header(dir)?;
    line(format_args!(
        "archive: store {}, epoch {}, from LSN {}, commit {}",
        Hex(&h.store_id),
        Hex(&h.store_epoch),
        h.start.pos.lsn,
        h.start.pos.seq
    ));
    if gone.get() {
        return Err(lost());
    }
    let listing = list(dir, &budget)?;
    let mut r = ArchiveReport {
        end: h.start,
        ..ArchiveReport::default()
    };
    // The place the next segment must begin at: none after a refusal.
    let mut next = Some(h.start);
    for &lsn in listing.iter() {
        if gone.get() {
            return Err(lost());
        }
        if lsn < h.start.pos.lsn {
            line(format_args!(
                "segment {}: before the archive's start, which prune-archive removes",
                Name(lsn)
            ));
            continue;
        }
        r.segments += 1;
        let path = segment_at(dir, lsn)?;
        let mut links = 0u64;
        let mut bad_blobs = 0u64;
        let mut entries = 0u64;
        let chunk = &mut *chunk;
        // Another archive's segment is found before its entries are
        // read, and once the report is lost nothing more is read.
        let read = read_segment(path.path(), &mut buf, (&h, lsn), &mut |eh, entry| {
            if gone.get() {
                return Err(lost());
            }
            entries += 1;
            archive::each_link(entry, eh, |l| {
                if gone.get() {
                    return Err(lost());
                }
                links += 1;
                if !check_blob(dir, &l, chunk, line)? {
                    bad_blobs += 1;
                }
                Ok::<(), FileError>(())
            })?;
            Ok(())
        });
        // A blob finding said is counted whatever the segment; its
        // entries and links only once it reads whole.
        r.findings += bad_blobs;
        // A segment that does not read whole, or is not this archive's,
        // is a finding; what follows it is not held to its end.
        let seg = match read {
            Ok(s) => {
                r.links += links;
                r.entries += entries;
                s
            }
            Err(
                e @ (FileError::Segment(_)
                | FileError::Io(..)
                | FileError::Archive(FOREIGN | MISNAMED)),
            ) => {
                finding(&mut r, line, lsn, &e);
                next = None;
                continue;
            }
            Err(e) => return Err(e),
        };
        if next.is_some_and(|n| n != seg.header.first) {
            let what = "does not begin where the archive before it ends";
            finding(&mut r, line, lsn, &what);
        }
        line(format_args!(
            "segment {}: {} entries, LSN {} to {}, commits {} to {}",
            Name(lsn),
            seg.seal.entries,
            seg.header.first.pos.lsn,
            seg.seal.end.pos.lsn,
            seg.header.first.pos.seq,
            seg.seal.end.pos.seq,
        ));
        next = Some(seg.seal.end);
        r.end = seg.seal.end;
    }
    line(format_args!(
        "segments {}, entries {}, blob links {}, to LSN {}, commit {}, findings {}",
        r.segments, r.entries, r.links, r.end.pos.lsn, r.end.pos.seq, r.findings
    ));
    if gone.get() {
        return Err(lost());
    }
    if r.findings > 0 {
        return Err(FileError::Findings(r.findings));
    }
    Ok(r)
}

fn finding(
    r: &mut ArchiveReport,
    line: &mut dyn FnMut(fmt::Arguments<'_>) -> bool,
    lsn: u64,
    what: &dyn fmt::Display,
) {
    r.findings += 1;
    line(format_args!("segment {}: {what}", Name(lsn)));
}

/// The distinct blob ids a prune keeps, at most `max`, in its budget. A
/// duplicate of one held is never refused; only a new id past `max` is.
/// They are sorted, and duplicates dropped, when the list fills, so a
/// sorted prefix answers whether an id is held without sorting again.
pub(crate) struct Links {
    ids: BudgetVec<[u8; 32]>,
    sorted: usize,
    max: usize,
    #[cfg(test)]
    sorts: usize,
}

impl Links {
    pub(crate) fn new(budget: &Budget, max: usize) -> Result<Self, FileError> {
        Ok(Links {
            ids: BudgetVec::new(budget).map_err(|_| FileError::Archive("memory"))?,
            sorted: 0,
            max,
            #[cfg(test)]
            sorts: 0,
        })
    }

    pub(crate) fn add(&mut self, id: &[u8; 32]) -> Result<(), FileError> {
        if self.in_sorted(id) {
            return Ok(());
        }
        if self.ids.len() >= self.max {
            self.settle();
            if self.in_sorted(id) {
                return Ok(());
            }
            if self.ids.len() >= self.max {
                return Err(FileError::Archive("more than 1048576 blobs linked"));
            }
        }
        self.ids
            .try_push(*id)
            .map_err(|_| FileError::Archive("memory"))
    }

    fn in_sorted(&self, id: &[u8; 32]) -> bool {
        self.ids
            .get(..self.sorted)
            .is_some_and(|s| s.binary_search(id).is_ok())
    }

    /// Sort and drop duplicates: every id is then in the sorted prefix.
    pub(crate) fn settle(&mut self) {
        if self.sorted < self.ids.len() {
            #[cfg(test)]
            {
                self.sorts += 1;
            }
            self.ids.sort_unstable();
            self.ids.dedup();
            self.sorted = self.ids.len();
        }
    }

    /// Whether `id` is held, once settled.
    pub(crate) fn holds(&self, id: &[u8; 32]) -> bool {
        self.in_sorted(id)
    }

    /// How many ids it holds, and how many times it has sorted them.
    #[cfg(test)]
    pub(crate) fn counts(&self) -> (usize, usize) {
        (self.ids.len(), self.sorts)
    }
}

/// Whether an archive holds a backup's place and continues it (DESIGN.md
/// §17): the one judgement `prune-archive` and `recover` both make,
/// fed what they read, in order. The place is the backup's log end: an
/// LSN, the last commit, the chain value and the clock there. The
/// archive's start, or the entry that ends there, must be that place
/// with a clock not past the backup's; the entry that begins there, in
/// the same segment or the next, must follow it in chain and commit
/// with a clock not behind. A segment that begins at the place must
/// begin with it. Once decided it takes no more.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PlaceCheck {
    place: td_db::superblock::LogPos,
    now_ms: i64,
    state: PlaceState,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PlaceState {
    /// Not reached yet.
    Seeking,
    /// Ends there: what comes next must follow it.
    Ended,
    /// Followed: held and continued.
    Held,
    /// Not this archive's place.
    Broken,
}

impl PlaceCheck {
    /// The check of the backup place `place`, clock `now_ms`, against
    /// the archive whose header is `h`: at its start, judged by it.
    pub(crate) fn new(h: &ArchiveHeader, place: td_db::superblock::LogPos, now_ms: i64) -> Self {
        let state = if place == h.start.pos {
            if h.start.now_ms <= now_ms {
                PlaceState::Ended
            } else {
                PlaceState::Broken
            }
        } else if place.lsn <= h.start.pos.lsn {
            PlaceState::Broken
        } else {
            PlaceState::Seeking
        };
        PlaceCheck {
            place,
            now_ms,
            state,
        }
    }

    /// The next entry read, in log order.
    pub(crate) fn entry(&mut self, eh: &EntryHeader) {
        let p = self.place;
        let follows = || {
            eh.lsn == p.lsn
                && eh.prev == p.chain
                && p.seq.checked_add(1) == Some(eh.first_seq)
                && eh.now_ms >= self.now_ms
        };
        self.state = match self.state {
            PlaceState::Seeking => {
                let end = eh.lsn.saturating_add(eh.size64());
                if end < p.lsn {
                    PlaceState::Seeking
                } else if end == p.lsn {
                    if (eh.last_seq(), eh.checksum) == (p.seq, p.chain) && eh.now_ms <= self.now_ms
                    {
                        PlaceState::Ended
                    } else {
                        PlaceState::Broken
                    }
                } else if follows() {
                    PlaceState::Held
                } else {
                    PlaceState::Broken
                }
            }
            PlaceState::Ended if follows() => PlaceState::Held,
            PlaceState::Ended => PlaceState::Broken,
            s => s,
        };
    }

    /// A segment's header `seg`, given before its entries: one that
    /// begins at the place's LSN begins with the place, the clock of the
    /// entry ending there not past the backup's.
    pub(crate) fn segment(&mut self, seg: &Header) {
        let f = seg.first;
        if f.pos.lsn == self.place.lsn && (f.pos != self.place || f.now_ms > self.now_ms) {
            self.state = PlaceState::Broken;
        }
    }

    /// Whether the archive was found not to hold the place.
    pub(crate) fn broken(&self) -> bool {
        self.state == PlaceState::Broken
    }

    /// The verdict once all is read: held, or the archive ends there.
    pub(crate) fn verdict(&self) -> Result<(), FileError> {
        match self.state {
            PlaceState::Ended | PlaceState::Held => Ok(()),
            _ => Err(FileError::Archive(
                "the archive does not hold the backup's place in its log",
            )),
        }
    }
}

/// What a prune did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Pruned {
    pub segments: u64,
    pub blobs: u64,
    /// The archive's start now.
    pub start: Place,
}

/// Prune the archive at `dir` to what recovery from the backup `before`
/// and any later one needs (DESIGN.md §17): its segments wholly before
/// the backup's place, and the blobs no segment it keeps links. The
/// directory must be a private epoch directory, and its lock is taken,
/// so no archiver runs; an archive whose server stopped without
/// draining it is refused, since its store's log may link blobs no
/// segment does yet. Before anything changes, every segment it keeps is
/// read whole: the archive's, each beginning where the one before ends,
/// the first at the backup's place or holding it. A gap or damage there
/// refuses, nothing changed. Then the header's new start is written,
/// so a crash leaves an archive whose segments before its start are
/// ignored until a prune removes them; then the files go.
pub fn prune_archive(
    dir: &Path,
    before: &Path,
    line: &mut dyn FnMut(fmt::Arguments<'_>) -> bool,
) -> Result<Pruned, FileError> {
    check_epoch_dir(dir)?;
    let _lock = lock_dir(dir)?;
    if present(
        at(dir, RUNNING, b"")?.path(),
        "look at the archive's running mark",
    )? {
        return Err(FileError::Archive(
            "its server stopped without draining it: start and stop the server first",
        ));
    }
    // The history's lock too: no recovery reads what this removes.
    let _history = lock_history(
        dir,
        false,
        "a recovery holds the archive: prune once it ends",
    )?;
    let h = read_header(dir)?;
    let input = File::open(before).map_err(|e| FileError::Io("open the backup", e))?;
    let base = td_db::backup::read(&input, &mut |_| Ok(()))
        .map_err(FileError::Stream)?
        .superblock;
    if base.store_id != h.store_id || base.store_epoch != h.store_epoch {
        return Err(FileError::Archive("a backup of another store or epoch"));
    }
    let pos = td_db::superblock::LogPos {
        lsn: base.log_lsn,
        seq: base.commit_seq,
        chain: base.log_chain,
    };
    if pos.lsn < h.start.pos.lsn {
        return Err(FileError::Archive("a backup before the archive's start"));
    }
    let budget = Budget::new(PRUNE_BUDGET).map_err(|_| FileError::Archive("memory"))?;
    let memory = |_| FileError::Archive("memory");
    let mut buf = BudgetVec::filled(&budget, MAX_ENTRY, 0u8).map_err(memory)?;
    let listing = list(dir, &budget)?;
    let kept = listing
        .get(listing.partition_point(|&l| l < h.start.pos.lsn)..)
        .unwrap_or_default();
    let gap = || FileError::Archive("a segment missing or not the archive's after the backup");
    let gap_before =
        || FileError::Archive("a segment missing or not the archive's before the backup");
    let unheld = || FileError::Archive("the archive does not hold the backup's place in its log");
    // The segment that begins at or holds the place, read whole: the
    // new start, and whether that segment stays.
    let i = kept.partition_point(|&l| l <= pos.lsn).checked_sub(1);
    // One walk from the start to the segment that begins at or holds
    // the place, each read only at its header and seal, each continuing
    // the one before and the last reaching the place: a break anywhere
    // in it is before the backup, and the start never moves over it.
    let mut from = h.start;
    for &lsn in kept.get(..i.map_or(0, |i| i + 1)).unwrap_or_default() {
        let seg = segment_ends(segment_at(dir, lsn)?.path())?;
        owned(&seg.header, &h, lsn)?;
        if seg.header.first != from {
            return Err(gap_before());
        }
        from = seg.seal.end;
    }
    if from.pos.lsn < pos.lsn {
        return Err(gap_before());
    }
    let mut links = Links::new(&budget, LINKS_MAX)?;
    let mut place = PlaceCheck::new(&h, pos, base.now_ms);
    let (start, mut before_end, rest) = match i {
        None => (h.start, h.start, kept),
        Some(i) => {
            let lsn = *kept.get(i).ok_or_else(unheld)?;
            let path = segment_at(dir, lsn)?;
            let seg = read_segment_placed(
                path.path(),
                &mut buf,
                (&h, lsn, None),
                &mut place,
                &mut |_, _| Ok(()),
            )?;
            let rest = kept.get(i + 1..).unwrap_or_default();
            if seg.seal.end.pos == pos {
                // It ends at the place: the next begins there, or the
                // archive ends there and keeps no segment.
                (seg.seal.end, seg.seal.end, rest)
            } else {
                // Kept whole: every blob it links stays.
                read_segment(path.path(), &mut buf, (&h, lsn), &mut |eh, entry| {
                    archive::each_link(entry, eh, |l| links.add(l.id))?;
                    Ok(())
                })?;
                (seg.header.first, seg.seal.end, rest)
            }
        }
    };
    // Every later segment, read whole: the archive's, continuing.
    for &lsn in rest {
        let path = segment_at(dir, lsn)?;
        let seg = read_segment_placed(
            path.path(),
            &mut buf,
            (&h, lsn, None),
            &mut place,
            &mut |eh, entry| {
                archive::each_link(entry, eh, |l| links.add(l.id))?;
                Ok(())
            },
        )?;
        if seg.header.first != before_end {
            return Err(gap());
        }
        before_end = seg.seal.end;
    }
    place.verdict()?;
    links.settle();
    if start.pos.lsn > h.start.pos.lsn {
        write_header(dir, &ArchiveHeader { start, ..h })?;
        // A report that cannot be written stops the prune, which says
        // where it stopped: as a crash after the header would.
        if !line(format_args!(
            "start: LSN {}, commit {}",
            start.pos.lsn, start.pos.seq
        )) {
            return Err(FileError::Archive(
                "standard output failed once the new start was written: what is before it \
                 stays until prune-archive runs again",
            ));
        }
    }
    let mut out = Pruned {
        start: if start.pos.lsn > h.start.pos.lsn {
            start
        } else {
            h.start
        },
        ..Pruned::default()
    };
    // Segments wholly before the start, this prune's or one a crash
    // stopped.
    for &lsn in listing.iter().filter(|&&l| l < out.start.pos.lsn) {
        if remove_own(segment_at(dir, lsn)?.path())? {
            out.segments += 1;
        }
    }
    let rd = std::fs::read_dir(dir).map_err(|e| FileError::Io("read the archive", e))?;
    for e in rd {
        let e = e.map_err(|e| FileError::Io("read the archive", e))?;
        let Some(id) = archive::parse_blob_name(e.file_name().as_bytes()) else {
            continue;
        };
        if !links.holds(&id) && remove_own(blob_at(dir, &id)?.path())? {
            out.blobs += 1;
        }
    }
    sync_dir(dir)?;
    if !line(format_args!(
        "pruned {} segments and {} blobs; the archive starts at LSN {}, commit {}",
        out.segments, out.blobs, out.start.pos.lsn, out.start.pos.seq
    )) {
        return Err(FileError::Archive(
            "standard output failed once the prune was done: the archive is pruned",
        ));
    }
    Ok(out)
}

/// What `archive-enable` did: the epoch directory and where its history
/// starts.
#[derive(Clone, Copy)]
pub struct Enabled {
    pub dir: At,
    pub start: Place,
}

/// Open the store at `path`, offline, its engine recovered: `f` with it.
fn with_engine<R>(
    path: &Path,
    f: impl FnOnce(
        &mut td_db::engine::Engine<'_, &td_db::io::FileStorage, td_db::io::SystemClock>,
    ) -> Result<R, FileError>,
) -> Result<R, FileError> {
    let admission = Budget::new(usize::MAX).map_err(|_| FileError::Archive("memory"))?;
    let file = crate::file::open(path)?;
    let storage = td_db::io::FileStorage::new(file).map_err(td_db::error::Error::Io)?;
    crate::file::with_recovered(&admission, &storage, &td_db::db::DbConfig::default(), f)
}

/// `archive-enable` (DESIGN.md §17): the store at `store`, offline, has
/// its log archived from its end on, under `parent`. Its epoch's
/// directory is made, private, and its header written, starting at the
/// log's end; then the store's flag is checkpointed with the archived
/// LSN there. A crash between leaves the directory with its header
/// alone, which another `archive-enable` writes again. A directory that
/// holds anything else is another history of the epoch's, refused.
pub fn enable(store: &Path, parent: &Path) -> Result<Enabled, FileError> {
    check_parent(parent)?;
    with_engine(store, |engine| {
        let sb = *engine.superblock();
        if sb.flags & td_db::superblock::FLAG_ARCHIVE != 0 {
            return Err(FileError::Archive("the store's log is archived already"));
        }
        let dir = epoch_dir(parent, &sb.store_id, &sb.store_epoch)?;
        td_fs::private_dir(dir.path())
            .map_err(|e| FileError::Io("make the archive's epoch directory", e))?;
        check_epoch_dir(dir.path())?;
        sync_dir(parent)?;
        // Its lock before anything in it is looked at: no server or
        // prune holds it meanwhile.
        let _lock = lock_dir(dir.path())?;
        let held = || {
            FileError::Archive(
                "the epoch's archive directory holds an archive already: move it away",
            )
        };
        let mut header = false;
        let mut tmp = false;
        let rd = std::fs::read_dir(dir.path()).map_err(|e| FileError::Io("read the archive", e))?;
        for e in rd {
            let e = e.map_err(|e| FileError::Io("read the archive", e))?;
            let n = e.file_name();
            match n.as_bytes() {
                HEADER => header = true,
                HEADER_TMP => tmp = true,
                // A prune's or a recovery's lock, no history: only as a
                // file of this user's, which they would take.
                PRUNE_LOCK => {
                    open_history(at(dir.path(), PRUNE_LOCK, b"")?.path())?;
                }
                _ => return Err(held()),
            }
        }
        // A header's temporary is a crash's, removed, only as a file of
        // this user's: anything else under its name refuses the enable
        // before it changes anything.
        if tmp && !remove_own(at(dir.path(), HEADER_TMP, b"")?.path())? {
            return Err(FileError::Archive(
                "the archive's archive.tmp is not a file of this user's: move it away",
            ));
        }
        // The log's end, durable: recovery's replay checkpointed.
        engine.checkpoint()?;
        let h = ArchiveHeader {
            store_id: sb.store_id,
            store_epoch: sb.store_epoch,
            start: Place {
                pos: engine.log_end(),
                now_ms: engine.superblock().now_ms,
            },
        };
        // A header there already is admitted only as the one this would
        // write, a crash's between it and the flag: any other starts a
        // second history of the epoch.
        if !header {
            write_header(dir.path(), &h)?;
        } else if read_header(dir.path()).ok() == Some(h) {
            // Its rename may not be durable yet: a crash's, or a
            // failed sync's, before the flag is set.
            sync_dir(dir.path())?;
        } else {
            return Err(held());
        }
        engine.set_archive(true)?;
        let start = h.start;
        Ok(Enabled { dir, start })
    })
}

/// `archive-disable` (DESIGN.md §17): the store at `store`, offline, no
/// longer has its log archived; its archive is left as it is. Whether
/// it was.
pub fn disable(store: &Path) -> Result<bool, FileError> {
    with_engine(store, |engine| {
        if engine.superblock().flags & td_db::superblock::FLAG_ARCHIVE == 0 {
            return Ok(false);
        }
        engine.set_archive(false)?;
        Ok(true)
    })
}
