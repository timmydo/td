//! Saving what td-web fetched into the human's Downloads (DESIGN.md §5,
//! "Saving"), and only there: in its jail td-web's home is its own
//! account's, and the human's Downloads reaches it only as the grant view
//! td-jail binds at `/home/td/Downloads` (td-web/DESIGN.md §3), so a save
//! there needs that view mounted and writable; on a host, run as the
//! human, it is the human's own `~/Downloads`. A save never overwrites:
//! it gives a fully written unnamed file the first free name of
//! `NAME`, `NAME (2)` and so on in the directory opened once. A failed
//! write leaves nothing to unlink.

use std::borrow::Cow;
use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use td_alloc::Reservations;
use td_url::Url;

/// A browser save asks for the whole file, never a range.
pub fn complete(status: u16) -> bool {
    (200..300).contains(&status) && status != 206
}

/// td-jail's application home (applications/jail.md): td-web's own
/// account's, in which `Downloads` is the human's only as a grant view.
pub const JAIL_HOME: &str = "/home/td";
/// What the human runs to let td-web save; it takes effect from td-web's
/// next start, as every grant does.
#[cfg(test)]
pub const GRANT: &str = "td-ctl grant application web rw Downloads";
/// The longest name kept, in bytes, before a copy's ` (N)`: well inside
/// Linux's 255.
pub const MAX_NAME: usize = 200;
/// The last short number: `NAME`, then `NAME (2)` to `NAME (100)`. After
/// these a copy is named by the time instead, so finding a free name stays
/// short however many are kept, and a finished download always gets one.
pub const MAX_COPIES: u32 = 100;
/// The least a save leaves free: this, or a twentieth of a smaller file
/// system. The disk is the whole system's, and a full one stops the
/// programs that write beside td-web, its own profile among them.
const RESERVE: u64 = 1 << 30;
/// The bytes written between two looks at the free space, far below
/// `RESERVE`, so that several saves at once cannot pass it unseen.
const LOOK: u64 = 16 << 20;
/// The longest extension kept apart from the name when it is cut or
/// numbered, its dot included.
const MAX_EXTENSION: usize = 16;
/// The most of `/proc/self/mountinfo` read; a jail's is a few KiB.
const MAX_MOUNTINFO: usize = 1 << 20;
/// What the name is when nothing names it.
const FALLBACK: &str = "download";
/// A saved file is the human's alone; every account granted Downloads
/// sees it as its own through its idmapped view.
const MODE: u32 = 0o600;
// x86-64 Linux's open flags; td builds for x86-64 alone.
const O_DIRECTORY: i32 = 0o200_000;
const O_NOFOLLOW: i32 = 0o400_000;
const O_TMPFILE: i32 = 0o20_000_000 | O_DIRECTORY;

/// Why nothing was saved, or what was left. Said in the status row; its
/// `Display` allocates nothing of its own.
#[derive(Debug)]
pub enum Refusal {
    /// `HOME` is unset, empty or not absolute, so there is no Downloads
    /// to find.
    NoHome,
    /// In the jail, no view is mounted at `/home/td/Downloads`.
    NoGrant,
    /// In the jail, the view is mounted read-only.
    ReadOnly,
    /// `/proc/self/mountinfo` could not be read.
    Mounts(io::Error),
    /// Downloads could not be opened as a directory without a link.
    Directory(io::Error),
    /// No memory for a name or a path.
    Memory,
    /// A name that is no one file's (`.`, `..`, empty or holding `/`),
    /// which `safe` never makes: refused again before it is created.
    Name,
    /// Every name tried exists.
    Taken,
    /// The file could not be created.
    Create(io::Error),
    /// No room: what the rest of the file takes, when the server said, and
    /// what is free beside `RESERVE`.
    Full {
        needs: Option<u64>,
        free: u64,
    },
    /// Closing the unnamed file discards the partial write.
    Write(io::Error),
    Stream(td_fetch_client::PullError),
}

impl Refusal {
    fn fallback(&self) -> &'static str {
        macro_rules! grant_help {
            ($reason:literal, $action:literal) => {
                concat!(
                    $reason,
                    "; td-ctl grant application web rw Downloads ",
                    $action,
                    " from td-web's next start"
                )
            };
        }
        match self {
            Self::NoHome => "not saved: HOME is not set to an absolute path",
            Self::NoGrant => grant_help!(
                "not saved: td-web has no grant of your Downloads",
                "gives it one"
            ),
            Self::ReadOnly => grant_help!(
                "not saved: td-web's grant of your Downloads is read-only",
                "makes it writable"
            ),
            Self::Memory => "not saved: no memory",
            Self::Name => "not saved: the name is not one file's",
            Self::Taken => "not saved: Downloads holds the name and every numbered copy",
            Self::Mounts(_) => "not saved: could not read td-web's mounts",
            Self::Directory(_) => "not saved: could not open Downloads",
            Self::Create(_) => "not saved: could not create the file",
            Self::Full { .. } => "not saved: the disk is full; make room and save it again",
            Self::Write(why) if out_of_room(why) => {
                "not saved: the disk is full; make room and save it again"
            }
            Self::Write(_) => "not saved: the write failed",
            Self::Stream(_) => "not saved: incomplete download",
        }
    }

    pub fn message(&self, admission: &impl Reservations) -> Cow<'static, str> {
        let fallback = Cow::Borrowed(self.fallback());
        match self {
            Self::NoHome
            | Self::NoGrant
            | Self::ReadOnly
            | Self::Memory
            | Self::Name
            | Self::Taken => fallback,
            _ => {
                td_alloc::format_in(admission, format_args!("{self}")).map_or(fallback, Cow::Owned)
            }
        }
    }
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoHome
            | Self::NoGrant
            | Self::ReadOnly
            | Self::Memory
            | Self::Name
            | Self::Taken => f.write_str(self.fallback()),
            Self::Mounts(why) => write!(f, "not saved: td-web's mounts: {why}"),
            Self::Directory(why) => write!(f, "not saved: Downloads: {why}"),
            Self::Create(why) => write!(f, "not saved: {why}"),
            Self::Stream(td_fetch_client::PullError::Service(td_fetch_client::Error::Io(
                detail,
            ))) if detail.is_empty() => f.write_str(self.fallback()),
            Self::Stream(why) => write!(f, "not saved: {why}"),
            Self::Full {
                needs: Some(needs),
                free,
            } => write!(
                f,
                "not saved: the file needs {} and the disk has {} free for it; make room and save \
                 it again",
                Size(*needs),
                Size(*free)
            ),
            Self::Full { needs: None, .. } => f.write_str(self.fallback()),
            Self::Write(why) if out_of_room(why) => f.write_str(self.fallback()),
            Self::Write(why) => write!(f, "not saved: {why}"),
        }
    }
}

impl From<td_alloc::Error> for Refusal {
    fn from(_: td_alloc::Error) -> Self {
        Self::Memory
    }
}

impl From<td_alloc::FormatError> for Refusal {
    fn from(_: td_alloc::FormatError) -> Self {
        Self::Memory
    }
}

/// Downloads, opened once as a directory without following a link: in
/// td-jail's application home only when the grant view is mounted there
/// writable, else (a host run as the human) `HOME`'s own. A host account
/// whose home is `/home/td` is taken for the jail and saves only into a
/// mount there.
pub fn downloads(admission: &impl Reservations, home: Option<&Path>) -> Result<File, Refusal> {
    let home = home
        .filter(|home| home.is_absolute())
        .ok_or(Refusal::NoHome)?;
    let home_bytes = home.as_os_str().as_bytes();
    let suffix = b"/Downloads";
    let mut target = Vec::new();
    let len = home_bytes
        .len()
        .checked_add(suffix.len())
        .ok_or(Refusal::Memory)?;
    td_alloc::reserve_vec_exact(admission, &mut target, len)?;
    td_alloc::extend_from_slice_in(admission, &mut target, home_bytes)?;
    td_alloc::extend_from_slice_in(admission, &mut target, suffix)?;
    if home == Path::new(JAIL_HOME) {
        match grant(&mountinfo(admission)?, &target) {
            Grant::None => return Err(Refusal::NoGrant),
            Grant::ReadOnly => return Err(Refusal::ReadOnly),
            Grant::Writable => {}
        }
    }
    let target = PathBuf::from(std::ffi::OsString::from_vec(target));
    OpenOptions::new()
        .read(true)
        .custom_flags(O_DIRECTORY | O_NOFOLLOW)
        .open(target)
        .map_err(Refusal::Directory)
}

/// What is mounted at a path, as this process's mount table says.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Grant {
    None,
    ReadOnly,
    Writable,
}

/// This process's mount table, at most `MAX_MOUNTINFO` bytes of it.
fn mountinfo(admission: &impl Reservations) -> Result<Vec<u8>, Refusal> {
    let mut file = File::open("/proc/self/mountinfo").map_err(Refusal::Mounts)?;
    let mut table = Vec::new();
    td_alloc::reserve_vec_exact(admission, &mut table, 16 << 10)?;
    let mut chunk = [0u8; 8 << 10];
    loop {
        let read = match file.read(&mut chunk) {
            Ok(0) => return Ok(table),
            Ok(read) => read,
            Err(why) if why.kind() == io::ErrorKind::Interrupted => continue,
            Err(why) => return Err(Refusal::Mounts(why)),
        };
        if table.len() + read > MAX_MOUNTINFO {
            return Err(Refusal::Mounts(io::Error::other(
                "the mount table is too long",
            )));
        }
        td_alloc::extend_from_slice_in(
            admission,
            &mut table,
            chunk.get(..read).unwrap_or_default(),
        )?;
    }
}

/// The one mount at `target` and whether it is read-only: mountinfo's
/// fifth field is the mount point, its sixth the mount's own options. A
/// target holding no space, tab, newline or backslash is written there as
/// it is, as `/home/td/Downloads` is. td-jail refuses a grant mountpoint
/// mountinfo repeats (`grant_mount_rows`), so a target listed twice is no
/// view it made, and no grant.
fn grant(mountinfo: &[u8], target: &[u8]) -> Grant {
    let mut found = Grant::None;
    let mut mounts = 0usize;
    for line in mountinfo.split(|&byte| byte == b'\n') {
        let mut fields = line.split(|&byte| byte == b' ');
        if fields.nth(4) != Some(target) {
            continue;
        }
        let read_only = fields
            .next()
            .unwrap_or_default()
            .split(|&byte| byte == b',')
            .any(|option| option == b"ro");
        mounts += 1;
        found = if read_only {
            Grant::ReadOnly
        } else {
            Grant::Writable
        };
    }
    if mounts == 1 {
        found
    } else {
        Grant::None
    }
}

/// The name a reply is saved under: its `content-disposition`'s filename,
/// else the last segment of its URL's path, percent-decoded, else
/// `download`; each made safe by `safe`.
pub fn name(
    admission: &impl Reservations,
    disposition: Option<&str>,
    url: &Url,
) -> Result<String, td_alloc::Error> {
    if let Some(name) = disposition
        .map(|value| disposition_name(admission, value))
        .transpose()?
        .flatten()
    {
        return Ok(name);
    }
    let path = url.path_and_query();
    let path = path.split('?').next().unwrap_or_default();
    let segment = path.rsplit('/').next().unwrap_or_default();
    if let Some(decoded) = percent_decoded(admission, segment.as_bytes())? {
        if let Ok(text) = std::str::from_utf8(&decoded) {
            if let Some(name) = safe(admission, text)? {
                return Ok(name);
            }
        }
    }
    td_alloc::string_in(admission, FALLBACK)
}

/// The filename a `content-disposition` names (RFC 6266): `filename*`
/// (RFC 8187) in UTF-8 or ISO-8859-1 before `filename`, made safe; none
/// when neither gives a name.
fn disposition_name(
    admission: &impl Reservations,
    value: &str,
) -> Result<Option<String>, td_alloc::Error> {
    let (mut extended, mut plain) = (None, None);
    // The disposition type comes first and names nothing.
    for parameter in parameters(value).skip(1) {
        let Some((key, raw)) = parameter.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let raw = raw.trim();
        if key.eq_ignore_ascii_case("filename*") && extended.is_none() {
            extended = Some(raw);
        } else if key.eq_ignore_ascii_case("filename") && plain.is_none() {
            plain = Some(raw);
        }
    }
    if let Some(raw) = extended {
        if let Some(name) = extended_value(admission, raw)? {
            return Ok(Some(name));
        }
    }
    match plain {
        Some(raw) => {
            let unquoted = unquoted(admission, raw)?;
            safe(admission, &unquoted)
        }
        None => Ok(None),
    }
}

/// `value`'s parameters, split at each `;` outside a quoted string.
fn parameters(value: &str) -> impl Iterator<Item = &str> {
    let mut quoted = false;
    let mut escaped = false;
    value.split(move |c| {
        if escaped {
            escaped = false;
            return false;
        }
        match c {
            '\\' if quoted => escaped = true,
            '"' => quoted = !quoted,
            ';' => return !quoted,
            _ => {}
        }
        false
    })
}

/// A token as it is, or a quoted string's text, its `\` escapes undone.
fn unquoted(admission: &impl Reservations, raw: &str) -> Result<String, td_alloc::Error> {
    let Some(inner) = raw.strip_prefix('"') else {
        return td_alloc::string_in(admission, raw);
    };
    let mut out = String::new();
    td_alloc::reserve_string_in(admission, &mut out, inner.len())?;
    let mut escaped = false;
    let mut bytes = [0u8; 4];
    for c in inner.chars() {
        if escaped {
            escaped = false;
        } else if c == '\\' {
            escaped = true;
            continue;
        } else if c == '"' {
            break;
        }
        td_alloc::push_str_in(admission, &mut out, c.encode_utf8(&mut bytes))?;
    }
    Ok(out)
}

/// An RFC 8187 value, `CHARSET'LANGUAGE'PERCENT-ENCODED`, decoded from
/// UTF-8 or ISO-8859-1 and made safe; none for another charset, bytes
/// that are not that charset's, or nothing left.
fn extended_value(
    admission: &impl Reservations,
    raw: &str,
) -> Result<Option<String>, td_alloc::Error> {
    let mut parts = raw.splitn(3, '\'');
    let (Some(charset), Some(_language), Some(encoded)) =
        (parts.next(), parts.next(), parts.next())
    else {
        return Ok(None);
    };
    let Some(bytes) = percent_decoded(admission, encoded.as_bytes())? else {
        return Ok(None);
    };
    if charset.eq_ignore_ascii_case("utf-8") {
        match std::str::from_utf8(&bytes) {
            Ok(text) => safe(admission, text),
            Err(_) => Ok(None),
        }
    } else if charset.eq_ignore_ascii_case("iso-8859-1") {
        let mut text = String::new();
        td_alloc::reserve_string_in(admission, &mut text, bytes.len().saturating_mul(2))?;
        let mut buffer = [0u8; 4];
        for &byte in &bytes {
            td_alloc::push_str_in(
                admission,
                &mut text,
                char::from(byte).encode_utf8(&mut buffer),
            )?;
        }
        safe(admission, &text)
    } else {
        Ok(None)
    }
}

/// `encoded` with each `%XX` made its byte; none when a `%` is not
/// followed by two hexadecimal digits.
fn percent_decoded(
    admission: &impl Reservations,
    encoded: &[u8],
) -> Result<Option<Vec<u8>>, td_alloc::Error> {
    decode(admission, encoded, true)
}

/// A fragment permits literal percent signs beside escapes.
pub(crate) fn fragment_bytes(
    admission: &impl Reservations,
    encoded: &[u8],
) -> Result<Option<Vec<u8>>, td_alloc::Error> {
    decode(admission, encoded, false)
}

fn decode(
    admission: &impl Reservations,
    encoded: &[u8],
    strict: bool,
) -> Result<Option<Vec<u8>>, td_alloc::Error> {
    let mut out = Vec::new();
    td_alloc::reserve_vec_exact(admission, &mut out, encoded.len())?;
    let mut at = 0;
    while let Some(&byte) = encoded.get(at) {
        if byte == b'%' {
            let digit = |offset: usize| {
                encoded
                    .get(at + offset)
                    .and_then(|&digit| char::from(digit).to_digit(16))
            };
            let (Some(high), Some(low)) = (digit(1), digit(2)) else {
                if strict {
                    return Ok(None);
                }
                td_alloc::push_in(admission, &mut out, byte)?;
                at += 1;
                continue;
            };
            td_alloc::push_in(admission, &mut out, (high * 16 + low) as u8)?;
            at += 3;
        } else {
            td_alloc::push_in(admission, &mut out, byte)?;
            at += 1;
        }
    }
    Ok(Some(out))
}

/// Whether `c` is left out of a name: a control character (C0, DEL, C1)
/// or a format character that reorders or hides what a name shows, the
/// set td's grant paths refuse (td-authd/DESIGN.md, "Workload grant
/// table").
fn hidden(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{061C}'
                | '\u{200B}'..='\u{200F}'
                | '\u{2028}'..='\u{202E}'
                | '\u{2060}'..='\u{2069}'
                | '\u{FEFF}'
        )
}

/// `raw` as a name in one directory: control and format characters left
/// out, `/` and `\` made `_`, dots and spaces dropped from its start in
/// any mix until neither leads (no hidden file, no `.` or `..`), spaces
/// from its end, and at most `MAX_NAME` bytes, cut at a character and
/// keeping a short extension; none when nothing is left. `raw` is bounded
/// already, by the fetch service's 8 KiB head line or by td-url's URL.
fn safe(admission: &impl Reservations, raw: &str) -> Result<Option<String>, td_alloc::Error> {
    let mut kept = String::new();
    td_alloc::reserve_string_in(admission, &mut kept, raw.len())?;
    let mut bytes = [0u8; 4];
    for c in raw.chars().filter(|&c| !hidden(c)) {
        let c = if c == '/' || c == '\\' { '_' } else { c };
        td_alloc::push_str_in(admission, &mut kept, c.encode_utf8(&mut bytes))?;
    }
    let trimmed = kept
        .trim_start_matches(|c: char| c == '.' || c.is_whitespace())
        .trim_end();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.len() <= MAX_NAME {
        return td_alloc::string_in(admission, trimmed).map(Some);
    }
    let (stem, extension) = split_extension(trimmed);
    let room = MAX_NAME - extension.len();
    let mut cut = room.min(stem.len());
    while !stem.is_char_boundary(cut) {
        cut -= 1;
    }
    let stem = stem.get(..cut).unwrap_or_default().trim_end();
    if stem.is_empty() {
        return Ok(None);
    }
    let mut out = td_alloc::string_in(admission, stem)?;
    td_alloc::push_str_in(admission, &mut out, extension)?;
    Ok(Some(out))
}

/// A name's stem and its extension, the last `.` on: an extension of at
/// most `MAX_EXTENSION` bytes after some stem, else none.
fn split_extension(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(dot) if dot > 0 && name.len() - dot <= MAX_EXTENSION => (
            name.get(..dot).unwrap_or(name),
            name.get(dot..).unwrap_or(""),
        ),
        _ => (name, ""),
    }
}

/// The `copy`th name tried for `name`: itself first, then `STEM (N)EXT`,
/// and past `MAX_COPIES` `STEM (DATE TIME)EXT`, `now` in UTC, then the same
/// with a number.
fn numbered(
    admission: &impl Reservations,
    candidate: &mut String,
    name: &str,
    copy: u32,
    now: i64,
) -> Result<(), Refusal> {
    candidate.clear();
    if copy <= 1 {
        td_alloc::push_str_in(admission, candidate, name)?;
    } else if copy > MAX_COPIES {
        let (stem, extension) = split_extension(name);
        let at = td_civil::unix_to_civil_utc(now);
        td_alloc::write_fmt_in(
            admission,
            candidate,
            format_args!(
                "{stem} ({:04}-{:02}-{:02} {:02}.{:02}.{:02}",
                at.year, at.month, at.day, at.hour, at.minute, at.second
            ),
        )?;
        if let again @ 2.. = copy - MAX_COPIES {
            td_alloc::write_fmt_in(admission, candidate, format_args!(", {again}"))?;
        }
        td_alloc::write_fmt_in(admission, candidate, format_args!("){extension}"))?;
    } else {
        let (stem, extension) = split_extension(name);
        td_alloc::write_fmt_in(
            admission,
            candidate,
            format_args!("{stem} ({copy}){extension}"),
        )?;
    }
    Ok(())
}

/// Whether a write failed for want of room: the disk's, or an account's
/// quota of it.
fn out_of_room(why: &io::Error) -> bool {
    matches!(
        why.kind(),
        io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded
    )
}

/// A size as a person reads one: three figures in decimal units.
pub(crate) struct Size(pub(crate) u64);

impl fmt::Display for Size {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        const UNITS: &[(u64, &str)] = &[
            (1_000_000_000_000, "TB"),
            (1_000_000_000, "GB"),
            (1_000_000, "MB"),
            (1_000, "kB"),
        ];
        match UNITS.iter().find(|(unit, _)| self.0 >= *unit) {
            Some((unit, name)) => {
                write!(
                    f,
                    "{}.{} {name}",
                    self.0 / unit,
                    self.0 % unit / (unit / 10)
                )
            }
            None => write!(f, "{} bytes", self.0),
        }
    }
}

/// What `space` leaves a save beside `RESERVE`.
fn room(space: td_fs::Space) -> u64 {
    space.free.saturating_sub(RESERVE.min(space.total / 20))
}

/// Watches the free space of the file system a save writes to, so that it
/// ends before the disk does.
pub struct Room<F> {
    space: F,
    /// Bytes that may be written before the next look: the room the last
    /// one found, less what was written since, and never over `LOOK`.
    clear: u64,
}

impl<F: Fn() -> io::Result<td_fs::Space>> Room<F> {
    /// `needs` is the file's length when it is known: one with no room for
    /// it is refused before its first byte.
    pub fn new(space: F, needs: Option<u64>) -> Result<Self, Refusal> {
        let watched = Self { space, clear: 0 };
        watched.look(needs, needs.unwrap_or(0))?;
        Ok(watched)
    }

    /// Before `step` bytes more are written. What was written before them
    /// is gone from the free space by then.
    pub fn step(&mut self, step: u64) -> Result<(), Refusal> {
        if step > self.clear {
            self.clear = self.look(None, step)?.min(LOOK).max(step);
        }
        self.clear -= step;
        Ok(())
    }

    /// The room there is, at least `step`. A file system that does not say
    /// has only its own refusal.
    fn look(&self, needs: Option<u64>, step: u64) -> Result<u64, Refusal> {
        match (self.space)().map(room) {
            Ok(free) if free < step => Err(Refusal::Full { needs, free }),
            Ok(free) => Ok(free),
            Err(_) => Ok(u64::MAX),
        }
    }
}

/// A save made: the name it took, and why the directory could not be
/// synced after it, if it could not, the file itself being whole and
/// synced.
#[derive(Debug)]
pub struct Stored {
    pub name: String,
    pub unsynced: Option<io::Error>,
}

/// Saves `body` in `directory` under the first free one of `name`'s
/// names, written whole and synced, then syncs the directory so its new
/// name lasts too.
pub fn store(
    admission: &impl Reservations,
    directory: &File,
    name: &str,
    body: &[u8],
) -> Result<Stored, Refusal> {
    store_with(
        admission,
        directory,
        name,
        |file| file.write_all(body).map_err(Refusal::Write),
        || true,
    )
}

/// No directory entry exists until the complete file is on disk.
/// Exclusive publication also handles a concurrent creator.
pub fn store_with(
    admission: &impl Reservations,
    directory: &File,
    name: &str,
    write: impl FnOnce(&mut File) -> Result<(), Refusal>,
    publish: impl FnOnce() -> bool,
) -> Result<Stored, Refusal> {
    store_with_sync(admission, directory, name, write, File::sync_all, publish)
}

fn store_with_sync(
    admission: &impl Reservations,
    directory: &File,
    name: &str,
    write: impl FnOnce(&mut File) -> Result<(), Refusal>,
    sync: impl FnOnce(&File) -> io::Result<()>,
    publish: impl FnOnce() -> bool,
) -> Result<Stored, Refusal> {
    if matches!(name, "" | "." | "..") || name.contains(['/', '\0']) {
        return Err(Refusal::Name);
    }
    let fd = directory.as_raw_fd();
    let path = td_alloc::format_in(admission, format_args!("/proc/self/fd/{fd}"))?;
    let mut file = OpenOptions::new()
        .write(true)
        .mode(MODE)
        .custom_flags(O_TMPFILE)
        .open(path)
        .map_err(Refusal::Create)?;
    write(&mut file)?;
    sync(&file).map_err(Refusal::Write)?;
    if !publish() {
        return Err(Refusal::Write(io::ErrorKind::Interrupted.into()));
    }
    let mut candidate = String::new();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |now| i64::try_from(now.as_secs()).unwrap_or(0));
    for copy in 1..=u32::MAX {
        numbered(admission, &mut candidate, name, copy, now)?;
        match td_fs::publish_unnamed(&file, directory, candidate.as_ref()) {
            Ok(()) => {
                return Ok(Stored {
                    name: candidate,
                    unsynced: directory.sync_all().err(),
                })
            }
            Err(why) if why.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(why) => return Err(Refusal::Create(why)),
        }
    }
    Err(Refusal::Taken)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};
    use td_fs::TempDir;

    static UNLIMITED: td_alloc::Alloc = td_alloc::Alloc::UNLIMITED;

    fn copy_name(name: &str, copy: u32) -> String {
        let mut candidate = String::new();
        numbered(&UNLIMITED, &mut candidate, name, copy, 1_798_293_787).unwrap();
        candidate
    }

    fn url(text: &str) -> Url {
        Url::parse(text).unwrap()
    }

    fn named(disposition: Option<&str>, at: &str) -> String {
        let url = url(at);
        name(&UNLIMITED, disposition, &url).unwrap()
    }

    #[test]
    fn a_disposition_names_the_file_before_the_url() {
        let at = "https://example.org/dl/get.php?id=7";
        assert_eq!(
            named(Some("attachment; filename=report.pdf"), at),
            "report.pdf"
        );
        assert_eq!(
            named(
                Some("attachment; filename=\"Q3 \\\"final\\\"; v2.pdf\""),
                at
            ),
            "Q3 \"final\"; v2.pdf",
            "a quoted string keeps its ; and its escaped quotes"
        );
        assert_eq!(
            named(
                Some(
                    "attachment; filename=\"fallback.txt\"; filename*=UTF-8''%E2%82%AC%20rates.txt"
                ),
                at
            ),
            "€ rates.txt",
            "filename* before filename"
        );
        assert_eq!(
            named(Some("attachment; FILENAME*=iso-8859-1'en'caf%E9.txt"), at),
            "café.txt"
        );
        assert_eq!(
            named(Some("inline"), at),
            "get.php",
            "the URL's last segment"
        );
        assert_eq!(
            named(
                Some("attachment; filename*=UTF-8''%FF%FE.txt; filename=ok.txt"),
                at
            ),
            "ok.txt",
            "bytes that are not UTF-8 fall back to filename"
        );
        assert_eq!(
            named(Some("attachment; filename*=koi8-r''x.txt"), at),
            "get.php"
        );
        assert_eq!(
            named(None, "https://example.org/a%20b/r%C3%A9sum%C3%A9.pdf"),
            "résumé.pdf"
        );
        assert_eq!(named(None, "https://example.org/"), "download");
        assert_eq!(named(None, "https://example.org/%ZZ"), "download");
        assert_eq!(named(None, "https://example.org/%FF"), "download");
    }

    #[test]
    fn a_hostile_disposition_names_one_plain_file() {
        let at = "https://example.org/x";
        let cases: &[(&str, &str)] = &[
            ("attachment; filename=\"../../.bashrc\"", "_.._.bashrc"),
            ("attachment; filename=\"/etc/passwd\"", "_etc_passwd"),
            (
                "attachment; filename=\"..\\\\..\\\\win.ini\"",
                "_.._win.ini",
            ),
            ("attachment; filename=\".hidden\"", "hidden"),
            ("attachment; filename=\"...\"", "x"),
            ("attachment; filename=\"   \"", "x"),
            ("attachment; filename*=UTF-8''a%00b%0Ac%1B.txt", "abc.txt"),
            (
                "attachment; filename*=UTF-8''invoice%E2%80%AEfdp.exe",
                "invoicefdp.exe",
            ),
            ("attachment; filename*=UTF-8''%E2%80%8B%EF%BB%BFok", "ok"),
            ("attachment; filename*=UTF-8''%C2%85x%7F", "x"),
            ("attachment; filename*=UTF-8''%2E%2E%2Fup", "_up"),
            // Dots and spaces in any mix lead nothing.
            ("attachment; filename=\". .bashrc\"", "bashrc"),
            ("attachment; filename=\". ..\"", "x"),
            ("attachment; filename=\". .\"", "x"),
            ("attachment; filename*=UTF-8''.%C2%A0.profile", "profile"),
            (
                "attachment; filename*=UTF-8''%2E%E3%80%80%2Ehidden",
                "hidden",
            ),
            ("attachment; filename=\"  . \t. x. \"", "x."),
        ];
        for (disposition, expected) in cases {
            assert_eq!(&named(Some(disposition), at), expected, "{disposition}");
        }
        // The URL's segment takes the same rule.
        for at in [
            "https://example.org/a/.%20..",
            "https://example.org/a/.%20.",
            "https://example.org/a/%20.%E3%80%80",
        ] {
            assert_eq!(named(None, at), "download", "{at}");
        }
        assert_eq!(named(None, "https://example.org/a/.%20.x"), "x");
    }

    #[test]
    fn a_long_name_is_cut_at_a_character_keeping_its_extension() {
        let long = format!("attachment; filename=\"{}.tar.gz\"", "é".repeat(300));
        let name = named(Some(&long), "https://example.org/x");
        assert!(name.len() <= MAX_NAME, "{}", name.len());
        assert!(name.ends_with("é.gz"), "{name}");
        // An extension past MAX_EXTENSION is cut with the rest.
        let long = format!(
            "attachment; filename=\"{}.{}\"",
            "a".repeat(250),
            "b".repeat(40)
        );
        let name = named(Some(&long), "https://example.org/x");
        assert_eq!(name, "a".repeat(MAX_NAME));
        // However long, the name keeps its extension.
        let long = format!("attachment; filename=\"{}.pdf\"", "€".repeat(2000));
        let name = named(Some(&long), "https://example.org/x");
        assert!(name.len() <= MAX_NAME && name.ends_with("€.pdf"), "{name}");
    }

    #[test]
    fn copies_are_numbered_before_the_extension() {
        assert_eq!(copy_name("a.pdf", 1), "a.pdf");
        assert_eq!(copy_name("a.pdf", 2), "a (2).pdf");
        assert_eq!(copy_name("archive.tar.gz", 3), "archive.tar (3).gz");
        assert_eq!(copy_name("README", 2), "README (2)");
        assert_eq!(copy_name("download", 100), "download (100)");
    }

    fn directory(temp: &TempDir) -> File {
        File::open(temp.path()).unwrap()
    }

    #[test]
    fn a_save_takes_the_first_free_name_and_overwrites_nothing() {
        let temp = TempDir::new("td-web-save").unwrap();
        std::fs::write(temp.join("a.pdf"), b"theirs").unwrap();
        std::fs::write(temp.join("a (2).pdf"), b"theirs too").unwrap();
        let dir = directory(&temp);
        assert_eq!(
            store(&UNLIMITED, &dir, "a.pdf", b"mine").unwrap().name,
            "a (3).pdf"
        );
        assert_eq!(std::fs::read(temp.join("a.pdf")).unwrap(), b"theirs");
        assert_eq!(
            std::fs::read(temp.join("a (2).pdf")).unwrap(),
            b"theirs too"
        );
        assert_eq!(std::fs::read(temp.join("a (3).pdf")).unwrap(), b"mine");
        let mode = std::fs::metadata(temp.join("a (3).pdf"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, MODE);
        assert_eq!(
            store(&UNLIMITED, &dir, "b", b"").unwrap().name,
            "b",
            "an empty body saves"
        );
        temp.cleanup().unwrap();
    }

    /// A finished download gets a name however many copies are kept: past
    /// `MAX_COPIES` the time names it, then the time and a number.
    #[test]
    fn past_the_last_short_number_the_time_names_a_copy() {
        assert_eq!(copy_name("n.txt", MAX_COPIES), "n (100).txt");
        assert_eq!(
            copy_name("n.txt", MAX_COPIES + 1),
            "n (2026-12-26 14.03.07).txt"
        );
        assert_eq!(
            copy_name("n.txt", MAX_COPIES + 2),
            "n (2026-12-26 14.03.07, 2).txt"
        );
        let temp = TempDir::new("td-web-save").unwrap();
        for copy in 1..MAX_COPIES {
            std::fs::write(temp.join(copy_name("n.txt", copy)), b"x").unwrap();
        }
        let dir = directory(&temp);
        let save = || store(&UNLIMITED, &dir, "n.txt", b"mine").unwrap().name;
        assert_eq!(save(), "n (100).txt");
        for _ in 0..3 {
            let name = save();
            assert!(
                name.starts_with("n (20") && name.ends_with(").txt"),
                "{name}"
            );
            assert_eq!(std::fs::read(temp.join(&name)).unwrap(), b"mine");
        }
        temp.cleanup().unwrap();
    }

    /// A save ends while `RESERVE` is still free, at once when the server
    /// said its length, and says what is needed and what there is.
    #[test]
    fn a_save_leaves_the_reserve_free_and_says_what_it_needs() {
        let space = |free| {
            move || {
                Ok(td_fs::Space {
                    total: 1 << 40,
                    free,
                })
            }
        };
        let fits = RESERVE + 5_000_000_000;
        assert!(Room::new(space(fits), Some(5_000_000_000)).is_ok());
        let refused = Room::new(space(fits), Some(5_000_000_001)).err().unwrap();
        assert_eq!(
            refused.to_string(),
            "not saved: the file needs 5.0 GB and the disk has 5.0 GB free for it; make room and \
             save it again"
        );
        // A small file system keeps a twentieth.
        let small = |free| move || Ok(td_fs::Space { total: 2000, free });
        assert!(Room::new(small(150), Some(50)).is_ok());
        assert!(Room::new(small(150), Some(51)).is_err());
        // Each step's bytes leave the free space as they are written.
        let disk = |room: u64| std::cell::Cell::new(RESERVE + room);
        let write = |free: &std::cell::Cell<u64>, needs, steps: u64, step: u64| {
            let space = || {
                Ok(td_fs::Space {
                    total: 1 << 40,
                    free: free.get(),
                })
            };
            let mut room = Room::new(space, needs)?;
            for _ in 0..steps {
                room.step(step)?;
                free.set(free.get() - step);
            }
            Ok(())
        };
        // A file that just fits is written to its end, past many looks.
        const FRAME: u64 = 64 << 10;
        let frames = 3 * LOOK / FRAME + 5;
        let free = disk(frames * FRAME);
        write(&free, Some(frames * FRAME), frames, FRAME).unwrap();
        assert_eq!(free.get(), RESERVE);
        // Of no known length: to the last byte of the room and no further,
        // and on a disk with none not at all.
        let free = disk(frames * FRAME);
        write(&free, None, frames, FRAME).unwrap();
        assert!(write(&free, None, 1, 1).is_err());
        let free = disk(LOOK + 2 * FRAME - 1);
        let full = write(&free, None, frames, FRAME).unwrap_err();
        assert_eq!(free.get(), RESERVE + FRAME - 1);
        // What others write between is seen at the next look.
        let free = disk(2 * LOOK);
        let space = || {
            Ok(td_fs::Space {
                total: 1 << 40,
                free: free.get(),
            })
        };
        let mut room = Room::new(space, None).ok().unwrap();
        assert!(room.step(LOOK).is_ok());
        free.set(RESERVE);
        assert!(room.step(1).is_err());
        assert!(
            matches!(full, Refusal::Full { needs: None, .. }),
            "{full:?}"
        );
        assert_eq!(
            full.to_string(),
            "not saved: the disk is full; make room and save it again"
        );
        // One that cannot be asked is not refused; the write itself tells.
        assert!(Room::new(|| Err(io::ErrorKind::Unsupported.into()), Some(u64::MAX)).is_ok());
        for kind in [io::ErrorKind::StorageFull, io::ErrorKind::QuotaExceeded] {
            assert_eq!(Refusal::Write(kind.into()).to_string(), full.to_string());
        }
        let temp = TempDir::new("td-web-save").unwrap();
        let here = td_fs::space(&directory(&temp)).unwrap();
        assert!(here.total >= here.free && here.total > 0, "{here:?}");
        temp.cleanup().unwrap();
    }

    #[test]
    fn a_size_is_said_in_three_figures() {
        for (bytes, said) in [
            (999, "999 bytes"),
            (1000, "1.0 kB"),
            (1_949_999, "1.9 MB"),
            (4_700_000_000, "4.7 GB"),
            (u64::MAX, "18446744.0 TB"),
        ] {
            assert_eq!(Size(bytes).to_string(), said);
        }
    }

    #[test]
    fn a_link_in_downloads_is_never_followed() {
        let temp = TempDir::new("td-web-save").unwrap();
        let downloads = temp.join("Downloads");
        std::fs::create_dir(&downloads).unwrap();
        let elsewhere = temp.join("elsewhere");
        std::fs::write(&elsewhere, b"precious").unwrap();
        // A link to a file, and a dangling one a create would follow.
        symlink(&elsewhere, downloads.join("x.txt")).unwrap();
        symlink(temp.join("made"), downloads.join("x (2).txt")).unwrap();
        let dir = File::open(&downloads).unwrap();
        assert_eq!(
            store(&UNLIMITED, &dir, "x.txt", b"mine").unwrap().name,
            "x (3).txt"
        );
        assert_eq!(std::fs::read(&elsewhere).unwrap(), b"precious");
        assert!(!temp.join("made").exists());
        // Downloads itself as a link is refused, not followed.
        let home = temp.join("home");
        std::fs::create_dir(&home).unwrap();
        symlink(&downloads, home.join("Downloads")).unwrap();
        assert!(matches!(downloads_of(&home), Err(Refusal::Directory(_))));
        temp.cleanup().unwrap();
    }

    /// The directory a save opened, even once its path names another.
    #[test]
    fn a_save_writes_in_the_directory_it_opened() {
        let temp = TempDir::new("td-web-save").unwrap();
        let home = temp.join("home");
        std::fs::create_dir_all(home.join("Downloads")).unwrap();
        let dir = downloads_of(&home).unwrap();
        std::fs::rename(home.join("Downloads"), temp.join("moved")).unwrap();
        symlink(temp.join("other"), home.join("Downloads")).unwrap();
        assert_eq!(store(&UNLIMITED, &dir, "f", b"1").unwrap().name, "f");
        assert_eq!(std::fs::read(temp.join("moved/f")).unwrap(), b"1");
        temp.cleanup().unwrap();
    }

    fn downloads_of(home: &Path) -> Result<File, Refusal> {
        downloads(&UNLIMITED, Some(home))
    }

    #[test]
    fn a_host_home_saves_into_its_own_downloads() {
        let temp = TempDir::new("td-web-save").unwrap();
        assert!(matches!(downloads(&UNLIMITED, None), Err(Refusal::NoHome)));
        for home in ["", "home", "./x"] {
            let refused = downloads(&UNLIMITED, Some(Path::new(home)));
            assert!(matches!(refused, Err(Refusal::NoHome)), "{home:?}");
        }
        let missing = downloads_of(&temp);
        assert!(matches!(missing, Err(Refusal::Directory(_))), "{missing:?}");
        std::fs::write(temp.join("Downloads"), b"").unwrap();
        assert!(matches!(downloads_of(&temp), Err(Refusal::Directory(_))));
        temp.cleanup().unwrap();
    }

    #[test]
    fn a_save_only_publishes_the_complete_file() {
        let temp = TempDir::new("td-web-save").unwrap();
        let dir = directory(&temp);
        let saved = store_with(
            &UNLIMITED,
            &dir,
            "big.bin",
            |file| {
                file.write_all(b"complete").map_err(Refusal::Write)?;
                assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 0);
                std::fs::write(temp.join("big.bin"), b"theirs").map_err(Refusal::Write)
            },
            || true,
        )
        .unwrap();
        assert_eq!(saved.name, "big (2).bin");
        assert_eq!(std::fs::read(temp.join("big.bin")).unwrap(), b"theirs");
        assert_eq!(
            std::fs::read(temp.join("big (2).bin")).unwrap(),
            b"complete"
        );
    }

    #[test]
    fn a_write_that_fails_leaves_no_partial_file() {
        let temp = TempDir::new("td-web-save").unwrap();
        let dir = directory(&temp);
        let failed = store_with(
            &UNLIMITED,
            &dir,
            "big.bin",
            |file| {
                file.write_all(b"abc").map_err(Refusal::Write)?;
                assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 0);
                Err(Refusal::Write(io::Error::other("the disk is full")))
            },
            || true,
        );
        let Err(Refusal::Write(why)) = failed else {
            panic!("{failed:?}");
        };
        assert_eq!(why.to_string(), "the disk is full");
        assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 0);
    }

    #[test]
    fn a_sync_failure_leaves_no_file_to_discard() {
        let temp = TempDir::new("td-web-save").unwrap();
        let failed = store_with_sync(
            &UNLIMITED,
            &directory(&temp),
            "big.bin",
            |file| file.write_all(b"whole").map_err(Refusal::Write),
            |file| {
                assert_eq!(file.metadata()?.len(), 5);
                Err(io::Error::other("sync failed"))
            },
            || panic!("failed sync must not publish"),
        );
        assert!(matches!(failed, Err(Refusal::Write(_))));
        assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 0);
    }

    #[test]
    fn a_name_that_is_not_one_file_s_is_refused_before_it_is_made() {
        let temp = TempDir::new("td-web-save").unwrap();
        let dir = directory(&temp);
        for name in ["", ".", "..", "a/b"] {
            let refused = store(&UNLIMITED, &dir, name, b"x");
            assert!(
                matches!(refused, Err(Refusal::Name)),
                "{name:?}: {refused:?}"
            );
        }
        assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 0);
        temp.cleanup().unwrap();
    }

    const MOUNTS: &str = "\
22 1 0:20 / / ro,nosuid,nodev - tmpfs tmpfs ro\n\
30 22 0:31 /@var/lib/td/applications/65540 /home/td rw,nosuid,nodev - btrfs /dev/vda2 rw\n";

    #[test]
    fn in_the_jail_only_a_writable_view_is_downloads() {
        let target = b"/home/td/Downloads";
        assert_eq!(grant(MOUNTS.as_bytes(), target), Grant::None);
        let writable = format!(
            "{MOUNTS}41 30 0:31 /@var/home/human/Downloads /home/td/Downloads \
             rw,nosuid,nodev,noexec,relatime,idmapped - btrfs /dev/vda2 rw\n"
        );
        assert_eq!(grant(writable.as_bytes(), target), Grant::Writable);
        let read_only = writable.replace("Downloads rw,", "Downloads ro,");
        assert_eq!(grant(read_only.as_bytes(), target), Grant::ReadOnly);
        // A directory below the home, or a mount elsewhere, is no grant.
        let below = format!("{MOUNTS}41 30 0:31 /@var/home/human/Downloads /home/td/Downloads/x rw - btrfs /dev/vda2 rw\n");
        assert_eq!(grant(below.as_bytes(), target), Grant::None);
        // A target listed twice is no view td-jail made.
        let stacked =
            format!("{writable}42 41 0:32 / /home/td/Downloads ro,nosuid - tmpfs tmpfs ro\n");
        assert_eq!(grant(stacked.as_bytes(), target), Grant::None);
    }

    #[test]
    fn refusals_preserve_their_cause_without_status_storage() {
        let none = td_alloc::Alloc::new(0);
        for why in [
            Refusal::NoHome,
            Refusal::NoGrant,
            Refusal::ReadOnly,
            Refusal::Memory,
            Refusal::Name,
            Refusal::Taken,
        ] {
            assert!(matches!(why.message(&none), Cow::Borrowed(_)));
            assert_eq!(why.message(&none), why.to_string());
        }
        for why in [
            Refusal::Directory(io::Error::other("missing directory")),
            Refusal::Mounts(io::Error::other("missing mount table")),
            Refusal::Create(io::Error::other("full")),
            Refusal::Write(io::Error::other("full")),
        ] {
            assert_eq!(why.message(&none), why.fallback());
            assert_eq!(why.message(&UNLIMITED), why.to_string());
        }
    }

    /// In td-jail's home a directory td-web could have made itself is
    /// not the human's Downloads: this process's own mount table has no
    /// view there.
    #[test]
    fn the_jail_home_needs_a_view() {
        assert!(matches!(
            mountinfo(&td_alloc::Alloc::new(0)),
            Err(Refusal::Memory)
        ));
        let mounted = mountinfo(&UNLIMITED).unwrap();
        if grant(&mounted, b"/home/td/Downloads") == Grant::None {
            let refused = downloads(&UNLIMITED, Some(Path::new(JAIL_HOME)));
            assert!(matches!(refused, Err(Refusal::NoGrant)), "{refused:?}");
            let said =
                td_alloc::format_in(&UNLIMITED, format_args!("{}", Refusal::NoGrant)).unwrap();
            assert!(said.contains(GRANT), "{said}");
        }
        let said = td_alloc::format_in(&UNLIMITED, format_args!("{}", Refusal::ReadOnly)).unwrap();
        assert!(said.contains("read-only") && said.contains(GRANT), "{said}");
    }
}
