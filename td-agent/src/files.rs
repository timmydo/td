//! The file tools' semantics (DESIGN.md §12): what `read_file`,
//! `write_file`, `edit_file` and `glob` do, as the tool host performs them
//! inside a jail instance (§2, §8). Confinement is the jail's mount
//! namespace, not path checks here; these hold the tools to what they
//! promise: absolute paths, bounded reads, the read-before-write digest,
//! exact edits and capped, sorted globs. Every refusal is a sentence the
//! model can act on.
//!
//! The digest is SHA-256 over the whole file, returned with every read,
//! partial ones included, and with every write. It is a correctness aid,
//! not a security check: the tool host is jail-controlled.

use std::fs::{self, File, OpenOptions};
use std::io::{Read as _, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use td_editor::files::WorkspaceReplacement;

use crate::sha256::{to_base16, Sha256};

/// The most lines one `read_file` shows.
pub const MAX_LINES: u64 = 2000;
/// The most bytes of numbered text one `read_file` shows.
pub const MAX_READ_BYTES: usize = 100 * 1024;
/// The longest line shown whole; a longer one is cut and says by how much.
pub const MAX_LINE_CHARS: usize = 2000;
/// The largest file `edit_file` takes, whole, into memory.
pub const MAX_EDIT_BYTES: u64 = 8 * 1024 * 1024;
/// The most paths one `glob` returns.
pub const MAX_GLOB: usize = 1000;
/// The most directory entries one `glob` looks at.
pub const MAX_GLOB_VISITS: usize = 200_000;
/// How much of a file's start is looked at for a NUL, which marks it
/// binary.
const SNIFF: usize = 8192;
/// The longest `glob` pattern, and the most `{` groups in one.
pub const MAX_PATTERN: usize = 1024;
pub const MAX_GROUPS: usize = 16;
/// `O_NONBLOCK` on Linux's x86-64, ARM and RISC-V, td's targets: opening
/// a FIFO with it does not wait for a writer.
const O_NONBLOCK: i32 = 0o4000;
/// Held from a replacement's digest check to its write, so two calls
/// that read the same file cannot both replace it. Writers outside the
/// tool host, in the jail, are not held.
static MUTATIONS: Mutex<()> = Mutex::new(());

/// The most bytes of one line kept to show: `MAX_LINE_CHARS` characters
/// of four bytes each, and one more, so a line is never held whole.
const LINE_KEEP: usize = 4 * MAX_LINE_CHARS + 4;

/// What a `read_file` found.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct View {
    /// The lines shown, each numbered as `cat -n` does.
    pub text: String,
    /// The whole file's digest.
    pub digest: String,
    /// The first line shown, counted from 1, and the last; `last` is
    /// `first - 1` when none is.
    pub first: u64,
    pub last: u64,
    /// The file's lines, whole.
    pub total: u64,
    /// Its bytes.
    pub bytes: u64,
    /// Whether it holds a NUL near its start, and so is shown as no lines.
    pub binary: bool,
    /// What else the reader should know: bytes that are not UTF-8, or a
    /// line cut.
    pub notes: Vec<String>,
}

impl View {
    /// The line to read on from, when the view stopped before the end.
    pub fn next(&self) -> Option<u64> {
        (!self.binary && self.last < self.total).then_some(self.last.saturating_add(1))
    }

    /// The result as the model is given it: the numbered lines, then a
    /// line saying what part this is and how to go on.
    pub fn render(&self, path: &str) -> String {
        let mut out = self.text.clone();
        let mut tail = Vec::new();
        if self.binary {
            tail.push(format!(
                "{path} is a binary file of {} bytes, not shown; its digest is in hand for write_file",
                self.bytes
            ));
        } else if self.total == 0 {
            tail.push(format!("{path} is empty ({} bytes)", self.bytes));
        } else if self.first > self.total {
            tail.push(format!(
                "{path} has {} lines; offset {} is past its end",
                self.total, self.first
            ));
        } else if let Some(next) = self.next() {
            tail.push(format!(
                "lines {}-{} of {}; read on with offset {next}",
                self.first, self.last, self.total
            ));
        }
        tail.extend(self.notes.iter().cloned());
        for line in tail {
            out.push_str(&format!("[{line}]\n"));
        }
        out
    }
}

/// What a `write_file` or `edit_file` left.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Written {
    /// The file's digest now, which a further edit expects.
    pub digest: String,
    /// Whether the file was made by this write.
    pub created: bool,
    /// How many places an edit replaced; 1 for a write.
    pub replaced: usize,
    pub bytes: u64,
}

/// What a `glob` matched.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Globbed {
    /// Absolute paths, sorted.
    pub paths: Vec<String>,
    /// Whether it stopped at `MAX_GLOB` matches or `MAX_GLOB_VISITS`
    /// entries, so there may be more.
    pub more: bool,
}

/// A path the model gave, which must be absolute; a relative one is
/// refused naming the worktrees it could be under (§12).
pub fn absolute(path: &str, name: &str, roots: &[PathBuf]) -> Result<PathBuf, String> {
    if path.is_empty() {
        return Err(format!("`{name}` is empty"));
    }
    let given = Path::new(path);
    if given.is_absolute() {
        return Ok(given.to_path_buf());
    }
    let roots = if roots.is_empty() {
        "none".to_string()
    } else {
        roots
            .iter()
            .map(|r| r.display().to_string())
            .collect::<Vec<_>>()
            .join(", ")
    };
    Err(format!(
        "`{name}` is {path:?}, a relative path; paths are absolute, under a worktree: {roots}"
    ))
}

/// The digest of a whole regular file, read in pieces.
pub fn digest_file(path: &Path) -> Result<String, String> {
    let shown = path.display().to_string();
    let admission = td_alloc::Alloc::UNLIMITED;
    let (mut file, _) = open_regular(&admission, path, &shown, "the digest")?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        let n = file
            .read(&mut buffer)
            .map_err(|e| format!("{shown}: {e}"))?;
        if n == 0 {
            return Ok(to_base16(&hasher.finalize()));
        }
        hasher.update(buffer.get(..n).unwrap_or_default());
    }
}

/// The digest of bytes in hand.
pub fn digest(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    to_base16(&hasher.finalize())
}

/// What `path` is, as the tools refuse it: missing, or a directory.
fn regular(
    admission: &td_alloc::Alloc,
    path: &Path,
    shown: &str,
    verb: &str,
) -> Result<fs::Metadata, String> {
    let failure = |args: std::fmt::Arguments<'_>| crate::workspace_slot::error_in(admission, args);
    let meta = fs::metadata(path).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => failure(format_args!("{shown} does not exist")),
        _ => failure(format_args!("{shown}: {e}")),
    })?;
    if meta.is_dir() {
        return Err(failure(format_args!(
            "{shown} is a directory; {verb} takes a file, and glob lists a directory"
        )));
    }
    if !meta.is_file() {
        return Err(failure(format_args!(
            "{shown} is not a regular file (a device, FIFO or socket); {verb} takes a regular file"
        )));
    }
    Ok(meta)
}

/// Opens a regular file to read: without waiting on a FIFO, and refused
/// when what was opened is not a regular file, whatever `path` was when
/// it was looked at, since a device or FIFO may never end.
fn open_regular(
    admission: &td_alloc::Alloc,
    path: &Path,
    shown: &str,
    verb: &str,
) -> Result<(File, fs::Metadata), String> {
    let failure = |args: std::fmt::Arguments<'_>| crate::workspace_slot::error_in(admission, args);
    regular(admission, path, shown, verb)?;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(O_NONBLOCK)
        .open(path)
        .map_err(|e| failure(format_args!("{shown}: {e}")))?;
    let meta = file
        .metadata()
        .map_err(|e| failure(format_args!("{shown}: {e}")))?;
    if !meta.is_file() {
        return Err(failure(format_args!(
            "{shown} is not a regular file (a device, FIFO or socket); {verb} takes a regular file"
        )));
    }
    Ok((file, meta))
}

/// `read_file`: lines `offset` (from 1) on, at most `limit` of them and
/// `MAX_LINES`, and at most `MAX_READ_BYTES` of numbered text; the digest
/// is always the whole file's, so the whole file is read, unless `cancel`
/// is set first.
pub fn read(
    path: &Path,
    offset: Option<u64>,
    limit: Option<u64>,
    cancel: &AtomicBool,
) -> Result<View, String> {
    let shown = path.display().to_string();
    let admission = td_alloc::Alloc::UNLIMITED;
    let (mut file, meta) = open_regular(&admission, path, &shown, "read_file")?;
    let first = offset.unwrap_or(1).max(1);
    let limit = limit.unwrap_or(MAX_LINES).clamp(1, MAX_LINES);
    let end = first.saturating_add(limit);
    let mut hasher = Sha256::new();
    let mut read = View {
        text: String::new(),
        digest: String::new(),
        first,
        last: first.saturating_sub(1),
        total: 0,
        bytes: meta.len(),
        binary: false,
        notes: Vec::new(),
    };
    let mut chunk = vec![0u8; 64 * 1024];
    // The line in progress: what is kept of it, the characters past
    // that, whether its last byte was `\r`, and whether it has begun.
    let mut line = Vec::new();
    let mut over = 0u64;
    let mut cr = false;
    let mut begun = false;
    let mut seen = 0usize;
    let mut so = Showing::default();
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(format!("reading {shown} was interrupted"));
        }
        let n = file.read(&mut chunk).map_err(|e| format!("{shown}: {e}"))?;
        if n == 0 {
            break;
        }
        let data = chunk.get(..n).unwrap_or_default();
        hasher.update(data);
        if seen < SNIFF && data.iter().take(SNIFF - seen).any(|b| *b == 0) {
            read.binary = true;
        }
        seen = seen.saturating_add(n);
        for piece in data.split_inclusive(|b| *b == b'\n') {
            let (body, ends) = match piece.strip_suffix(b"\n") {
                Some(body) => (body, true),
                None => (piece, false),
            };
            begun = true;
            let number = read.total.saturating_add(1);
            let wanted = !read.binary && !so.full && number >= first && number < end;
            if wanted {
                let room = LINE_KEEP.saturating_sub(line.len()).min(body.len());
                let (kept, rest) = body.split_at(room);
                line.extend_from_slice(kept);
                over = over.saturating_add(characters(rest));
                if let Some(last) = body.last() {
                    cr = *last == b'\r';
                }
            }
            if ends {
                read.total = number;
                if wanted {
                    so.take(&mut read, &line, over, cr);
                }
                line.clear();
                (over, cr, begun) = (0, false, false);
            }
        }
    }
    if begun {
        read.total = read.total.saturating_add(1);
        if !read.binary && !so.full && read.total >= first && read.total < end {
            so.take(&mut read, &line, over, cr);
        }
    }
    read.digest = to_base16(&hasher.finalize());
    if read.binary {
        read.text.clear();
        read.last = first.saturating_sub(1);
    } else {
        if so.lossy {
            read.notes
                .push("some lines are not UTF-8; their invalid bytes show as \u{fffd}".into());
        }
        if so.cut > 0 {
            read.notes.push(format!(
                "{} lines longer than {MAX_LINE_CHARS} characters are cut",
                so.cut
            ));
        }
    }
    Ok(read)
}

/// What a read has shown so far, past its text.
#[derive(Default)]
struct Showing {
    /// A line held bytes that are not UTF-8.
    lossy: bool,
    /// The lines cut.
    cut: u64,
    /// The next line would pass `MAX_READ_BYTES`, so no more are shown.
    full: bool,
}

impl Showing {
    /// Shows the line just ended, the view's last, unless it is full.
    fn take(&mut self, read: &mut View, line: &[u8], over: u64, cr: bool) {
        let number = read.total;
        let (numbered, lossy, long) = numbered(number, line, over, cr);
        if read.text.len().saturating_add(numbered.len()) > MAX_READ_BYTES {
            self.full = true;
            return;
        }
        self.lossy |= lossy;
        self.cut = self.cut.saturating_add(u64::from(long));
        read.text.push_str(&numbered);
        read.last = number;
    }
}

/// How many characters `bytes` holds, as UTF-8: its bytes that are not
/// continuation bytes.
fn characters(bytes: &[u8]) -> u64 {
    bytes.iter().filter(|b| **b & 0xC0 != 0x80).count() as u64
}

/// One line as `read_file` shows it, from what was kept of it and the
/// characters past that; with whether it held bytes that are not UTF-8
/// and whether it was cut.
fn numbered(number: u64, kept: &[u8], mut over: u64, cr: bool) -> (String, bool, bool) {
    let mut body = kept;
    if over == 0 {
        body = body.strip_suffix(b"\r").unwrap_or(body);
    } else {
        over = over.saturating_sub(u64::from(cr));
        // A character the keeping cut in two is counted, not shown.
        if let Err(e) = std::str::from_utf8(body) {
            if e.error_len().is_none() {
                body = body.get(..e.valid_up_to()).unwrap_or(body);
                over = over.saturating_add(1);
            }
        }
    }
    let text = String::from_utf8_lossy(body);
    let lossy = matches!(text, std::borrow::Cow::Owned(_));
    let mut line: String = text.chars().take(MAX_LINE_CHARS).collect();
    let more = (text.chars().count() as u64)
        .saturating_add(over)
        .saturating_sub(MAX_LINE_CHARS as u64);
    if more > 0 {
        line.push_str(&format!(" [... {more} more characters]"));
    }
    (format!("{number:>6}\t{line}\n"), lossy, more > 0)
}

/// The refusal of a replacement whose digest does not match: `expected`
/// is the digest of this conversation's last read or write of the file,
/// and `now` the digest it has.
fn unchanged(
    admission: &td_alloc::Alloc,
    shown: &str,
    now: &[u8; 32],
    expected: Option<&str>,
) -> Result<(), String> {
    let failure = |args: std::fmt::Arguments<'_>| crate::workspace_slot::error_in(admission, args);
    let Some(expected) = expected else {
        return Err(failure(format_args!(
            "{shown} exists and this conversation has not read it; read it with read_file before replacing or editing it"
        )));
    };
    let mut digest = [0; 32];
    if td_encoding::from_hex_into(expected.as_bytes(), &mut digest) == Some(now.len())
        && &digest == now
    {
        return Ok(());
    }
    Err(failure(format_args!(
        "{shown} changed since this conversation last read it; read it again with read_file"
    )))
}

fn shown_path<'a>(
    admission: &td_alloc::Alloc,
    path: &'a Path,
) -> Result<std::borrow::Cow<'a, str>, String> {
    if let Some(text) = path.to_str() {
        return Ok(std::borrow::Cow::Borrowed(text));
    }
    td_alloc::format_in(admission, format_args!("{}", path.display()))
        .map(std::borrow::Cow::Owned)
        .map_err(|_| String::new())
}

fn hash_bytes(bytes: &[u8]) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(bytes);
    hash.finalize()
}

fn hash_text(admission: &td_alloc::Alloc, bytes: &[u8]) -> Result<String, String> {
    crate::store::hex_in(admission, &hash_bytes(bytes)).map_err(|_| String::new())
}

fn present_hash(admission: &td_alloc::Alloc, path: &Path, shown: &str) -> Result<[u8; 32], String> {
    let (file, _) = open_regular(admission, path, shown, "the digest")?;
    crate::sha256::reader_digest(file)
        .map_err(|e| crate::workspace_slot::error_in(admission, format_args!("{shown}: {e}")))
}

fn diagnostic_space(
    admission: &td_alloc::Alloc,
    path_bytes: usize,
    completed: usize,
) -> Result<String, String> {
    let mut text = String::new();
    // An editor failure can quote its canonical temporary path even when the
    // tool's path is a short symlink. Rust's debug escapes take up to six
    // bytes per input byte. Linux pathname syscalls take at most 4096 bytes.
    let room = path_bytes
        .saturating_mul(3)
        .saturating_add(6 * 4096 + 512)
        .saturating_add(completed);
    td_alloc::reserve_string_in(admission, &mut text, room).map_err(|_| String::new())?;
    Ok(text)
}

fn mutation_error(
    admission: &td_alloc::Alloc,
    space: &mut String,
    args: std::fmt::Arguments<'_>,
) -> String {
    space.clear();
    if td_alloc::write_fmt_in(admission, space, args).is_err() {
        space.clear();
        space.push_str(
            "file operation failed; verify the destination and temporary files before retrying",
        );
    }
    std::mem::take(space)
}

fn put(
    space: &mut String,
    admission: &td_alloc::Alloc,
    path: &Path,
    shown: &impl std::fmt::Display,
    bytes: &[u8],
    observed: Option<&fs::Metadata>,
) -> Result<(), String> {
    let result = match observed {
        Some(meta) => {
            WorkspaceReplacement::inspect(path, meta).and_then(|target| target.write(path, bytes))
        }
        None => td_editor::files::create_workspace_file(path, bytes),
    };
    result.map_err(|e| mutation_error(admission, space, format_args!("{shown}: {e}")))
}

/// `write_file`: creates `path`, with its missing directories, or replaces
/// it when `expected` is the digest it has now (§12).
pub fn write(
    admission: &td_alloc::Alloc,
    path: &Path,
    content: &str,
    expected: Option<&str>,
) -> Result<Written, String> {
    write_checked(admission, path, content, expected, false)
}

pub(crate) fn write_checked(
    admission: &td_alloc::Alloc,
    path: &Path,
    content: &str,
    expected: Option<&str>,
    replacement_only: bool,
) -> Result<Written, String> {
    let failure = |args: std::fmt::Arguments<'_>| crate::workspace_slot::error_in(admission, args);
    let shown = shown_path(admission, path)?;
    let _held = MUTATIONS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let observed = match fs::metadata(path) {
        Ok(meta) if meta.is_dir() => {
            return Err(failure(format_args!(
                "{shown} is a directory; write_file writes a file"
            )))
        }
        Ok(meta) => {
            let now = present_hash(admission, path, &shown)?;
            unchanged(admission, &shown, &now, expected)?;
            Some(meta)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if replacement_only {
                return Err(failure(format_args!(
                    "{shown} disappeared since it was read"
                )));
            }
            if fs::symlink_metadata(path).is_ok() {
                return Err(failure(format_args!(
                    "{shown} is a symbolic link to nothing; write to the path it names, or remove the link"
                )));
            }
            None
        }
        Err(e) => return Err(failure(format_args!("{shown}: {e}"))),
    };
    let result_hash = hash_text(admission, content.as_bytes())?;
    let mut space = diagnostic_space(admission, path.as_os_str().len(), 0)?;
    if observed.is_none() {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| {
                mutation_error(
                    admission,
                    &mut space,
                    format_args!("{}: {e}", parent.display()),
                )
            })?;
        }
    }
    put(
        &mut space,
        admission,
        path,
        &shown,
        content.as_bytes(),
        observed.as_ref(),
    )?;
    Ok(Written {
        digest: result_hash,
        created: observed.is_none(),
        replaced: 1,
        bytes: content.len() as u64,
    })
}

fn read_edit_bytes(
    admission: &td_alloc::Alloc,
    file: File,
    meta: &fs::Metadata,
    shown: &str,
) -> Result<Vec<u8>, String> {
    let mut file = file.take(MAX_EDIT_BYTES.saturating_add(1));
    let capacity = usize::try_from(meta.len().min(MAX_EDIT_BYTES.saturating_add(1)))
        .map_err(|_| String::new())?;
    let mut bytes = td_alloc::with_capacity_in(admission, capacity).map_err(|_| String::new())?;
    let mut chunk = [0; 8192];
    loop {
        let count = match file.read(&mut chunk) {
            Ok(0) => return Ok(bytes),
            Ok(count) => count,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => {
                return Err(
                    td_alloc::format_in(admission, format_args!("{shown}: {error}"))
                        .unwrap_or_default(),
                )
            }
        };
        td_alloc::extend_from_slice_in(
            admission,
            &mut bytes,
            chunk.get(..count).ok_or_else(String::new)?,
        )
        .map_err(|_| String::new())?;
    }
}

/// `edit_file`: replaces `old` with `new` in `path`, which must hold it
/// exactly once, or at least once with `all` (§12). No fuzzy matching.
pub fn edit(
    admission: &td_alloc::Alloc,
    path: &Path,
    old: &str,
    new: &str,
    all: bool,
    expected: Option<&str>,
) -> Result<Written, String> {
    let failure = |args: std::fmt::Arguments<'_>| crate::workspace_slot::error_in(admission, args);
    let shown = shown_path(admission, path)?;
    if old.is_empty() {
        return Err(failure(format_args!("`old_string` is empty; give the exact text to replace, or create the file with write_file")));
    }
    if old == new {
        return Err(failure(format_args!(
            "`old_string` and `new_string` are the same; nothing would change"
        )));
    }
    let _held = MUTATIONS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (file, meta) = open_regular(admission, path, &shown, "edit_file")?;
    let too_big = |bytes: u64| {
        failure(format_args!(
            "{shown} is {bytes} bytes, past edit_file's {MAX_EDIT_BYTES}; change it with sed"
        ))
    };
    if meta.len() > MAX_EDIT_BYTES {
        return Err(too_big(meta.len()));
    }
    // Bounded by what is read, not by the length looked at first.
    let bytes = read_edit_bytes(admission, file, &meta, &shown)?;
    if bytes.len() as u64 > MAX_EDIT_BYTES {
        return Err(too_big(bytes.len() as u64));
    }
    unchanged(admission, &shown, &hash_bytes(&bytes), expected)?;
    let text = String::from_utf8(bytes).map_err(|_| {
        failure(format_args!(
            "{shown} is not UTF-8 text; change it with sed"
        ))
    })?;
    let count = text.matches(old).count();
    if count == 0 {
        return Err(failure(format_args!(
            "`old_string` is not in {shown}; read the file again and copy the text exactly, whitespace and indentation included"
        )));
    }
    if count > 1 && !all {
        return Err(failure(format_args!(
            "`old_string` occurs {count} times in {shown}; include more of the surrounding text so it occurs once, or set replace_all to replace every one"
        )));
    }
    let capacity = count
        .checked_mul(new.len())
        .and_then(|growth| {
            text.len()
                .checked_sub(count.checked_mul(old.len())?)?
                .checked_add(growth)
        })
        .ok_or_else(String::new)?;
    let mut changed = String::new();
    td_alloc::reserve_string_in(admission, &mut changed, capacity).map_err(|_| String::new())?;
    let mut parts = text.split(old);
    td_alloc::push_str_in(admission, &mut changed, parts.next().unwrap_or_default())
        .map_err(|_| String::new())?;
    for tail in parts {
        td_alloc::push_str_in(admission, &mut changed, new).map_err(|_| String::new())?;
        td_alloc::push_str_in(admission, &mut changed, tail).map_err(|_| String::new())?;
    }
    let result_hash = hash_text(admission, changed.as_bytes())?;
    let mut space = diagnostic_space(admission, path.as_os_str().len(), 0)?;
    put(
        &mut space,
        admission,
        path,
        &shown,
        changed.as_bytes(),
        Some(&meta),
    )?;
    Ok(Written {
        digest: result_hash,
        created: false,
        replaced: count,
        bytes: changed.len() as u64,
    })
}

/// What `apply_patch` did: a line for each file, and each file's digest
/// now, none for one deleted or moved away.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Patched {
    pub said: Vec<String>,
    pub digests: Vec<(String, Option<String>)>,
}

/// One file's change, checked and ready to land.
enum Landing {
    Add {
        at: PathBuf,
        text: String,
    },
    Delete {
        at: PathBuf,
    },
    Update {
        target: WorkspaceReplacement,
        at: PathBuf,
        text: String,
    },
    Move {
        at: PathBuf,
        to: PathBuf,
        text: String,
        mode: u32,
    },
}

/// `apply_patch`: every file `patch` names, each resolved by `resolve`,
/// checked before any is written (§12). A file it changes must be one
/// this conversation read, unchanged since (`expected`, by the path as
/// the patch spells it), and open for writing; one it adds, or moves a
/// file to, must not exist; two names of one file are refused. Hunks
/// match exactly (`patch::apply`). A write that fails after others
/// landed says which did.
pub fn patch(
    admission: &td_alloc::Alloc,
    patch: &crate::patch::Patch,
    expected: &[(String, String)],
    resolve: &dyn Fn(&str) -> Result<PathBuf, String>,
) -> Result<Patched, String> {
    let failure = |args: std::fmt::Arguments<'_>| crate::workspace_slot::error_in(admission, args);
    use crate::patch::{self as grammar, Op};
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let _held = MUTATIONS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let expected_of = |path: &str| {
        expected
            .iter()
            .find(|(named, _)| named == path)
            .map(|(_, digest)| digest.as_str())
    };
    let absent = |at: &Path, shown: &str, what: &str| {
        match fs::symlink_metadata(at) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Ok(_) => Err(failure(format_args!(
            "{shown} exists; {what} makes a new file, so update it with *** Update File, or delete it first"
        ))),
        Err(e) => Err(failure(format_args!("{shown}: {e}"))),
    }
    };
    let bounded = |shown: &str, text: &str| {
        if text.len() as u64 > MAX_EDIT_BYTES {
            Err(failure(format_args!(
                "{shown} would be {} bytes, past apply_patch's {MAX_EDIT_BYTES}",
                text.len()
            )))
        } else {
            Ok(())
        }
    };
    // An existing file the patch changes: not a link it would move or
    // remove, nor a second name of a file already named, and, for one
    // changed in place, open for writing, so a read-only file or mount
    // is found before anything lands. Removing a file needs its
    // directory written instead, which is found when it is done.
    let mut identities = Vec::new();
    let mut existing = |at: &Path, shown: &str, in_place: bool| {
        let meta = fs::symlink_metadata(at).map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => failure(format_args!("{shown} does not exist")),
            _ => failure(format_args!("{shown}: {e}")),
        })?;
        if meta.file_type().is_symlink() && !in_place {
            return Err(failure(format_args!(
                "{shown} is a symbolic link; a patch moves or deletes a file, so change the link with shell"
            )));
        }
        let meta = regular(admission, at, shown, "apply_patch")?;
        let identity = (meta.dev(), meta.ino());
        if identities.contains(&identity) {
            return Err(failure(format_args!(
                "{shown} is a second name of a file the patch already changes; a patch changes each file once"
            )));
        }
        td_alloc::push_in(admission, &mut identities, identity).map_err(|_| String::new())?;
        Ok(meta)
    };
    // The file's text, as `edit` reads it: bounded, unchanged since this
    // conversation's last read by the digest of the very bytes it gives,
    // and UTF-8.
    let text_of = |at: &Path, shown: &str, path: &str| -> Result<String, String> {
        let (file, meta) = open_regular(admission, at, shown, "apply_patch")?;
        if meta.len() > MAX_EDIT_BYTES {
            return Err(failure(format_args!(
                "{shown} is {} bytes, past apply_patch's {MAX_EDIT_BYTES}; change it with sed",
                meta.len()
            )));
        }
        let bytes = read_edit_bytes(admission, file, &meta, shown)?;
        if bytes.len() as u64 > MAX_EDIT_BYTES {
            return Err(failure(format_args!(
                "{shown} is past apply_patch's {MAX_EDIT_BYTES} bytes; change it with sed"
            )));
        }
        unchanged(admission, shown, &hash_bytes(&bytes), expected_of(path))?;
        String::from_utf8(bytes).map_err(|_| {
            failure(format_args!(
                "{shown} is not UTF-8 text; change it with sed"
            ))
        })
    };
    let mut landings =
        td_alloc::with_capacity_in(admission, patch.ops.len()).map_err(|_| String::new())?;
    let mut patched = Patched {
        said: td_alloc::with_capacity_in(admission, patch.ops.len()).map_err(|_| String::new())?,
        digests: td_alloc::with_capacity_in(admission, patch.ops.len().saturating_mul(2))
            .map_err(|_| String::new())?,
    };
    for op in &patch.ops {
        let path = op.path();
        let at = resolve(path)?;
        let shown = shown_path(admission, &at)?;
        let landing = match op {
            Op::Add { lines, .. } => {
                absent(&at, &shown, "*** Add File")?;
                let text = grammar::added(admission, lines)?;
                bounded(&shown, &text)?;
                Landing::Add { at, text }
            }
            Op::Delete { .. } => {
                existing(&at, &shown, false)?;
                unchanged(
                    admission,
                    &shown,
                    &present_hash(admission, &at, &shown)?,
                    expected_of(path),
                )?;
                Landing::Delete { at }
            }
            Op::Update { to, hunks, .. } => {
                let meta = existing(&at, &shown, to.is_none())?;
                let text = grammar::apply(admission, &shown, &text_of(&at, &shown, path)?, hunks)?;
                bounded(&shown, &text)?;
                match to {
                    None => {
                        let target = WorkspaceReplacement::inspect(&at, &meta).map_err(|e| {
                            td_alloc::format_in(
                                admission,
                                format_args!("{shown} cannot be written: {e}"),
                            )
                            .unwrap_or_default()
                        })?;
                        Landing::Update { at, text, target }
                    }
                    Some(to) => {
                        let to = resolve(to)?;
                        absent(&to, &shown_path(admission, &to)?, "*** Move to")?;
                        Landing::Move {
                            at,
                            to,
                            text,
                            // Not set-id or sticky on new content, as
                            // a write in place would clear them.
                            mode: meta.permissions().mode() & 0o777,
                        }
                    }
                }
            }
        };
        let path = td_alloc::string_in(admission, op.path()).map_err(|_| String::new())?;
        match (op, &landing) {
            (Op::Add { lines, .. }, Landing::Add { text, .. }) => {
                td_alloc::push_in(
                    admission,
                    &mut patched.said,
                    td_alloc::format_in(
                        admission,
                        format_args!("added {path} ({} lines)", lines.len()),
                    )
                    .map_err(|_| String::new())?,
                )
                .map_err(|_| String::new())?;
                td_alloc::push_in(
                    admission,
                    &mut patched.digests,
                    (path, Some(hash_text(admission, text.as_bytes())?)),
                )
                .map_err(|_| String::new())?;
            }
            (Op::Delete { .. }, _) => {
                td_alloc::push_in(
                    admission,
                    &mut patched.said,
                    td_alloc::format_in(admission, format_args!("deleted {path}"))
                        .map_err(|_| String::new())?,
                )
                .map_err(|_| String::new())?;
                td_alloc::push_in(admission, &mut patched.digests, (path, None))
                    .map_err(|_| String::new())?;
            }
            (Op::Update { to, hunks, .. }, landing) => {
                let text = match landing {
                    Landing::Update { text, .. } | Landing::Move { text, .. } => text.as_str(),
                    _ => return Err(String::new()),
                };
                let hunks = match hunks.len() {
                    0 => String::new(),
                    1 => td_alloc::string_in(admission, " (1 hunk)").map_err(|_| String::new())?,
                    n => td_alloc::format_in(admission, format_args!(" ({n} hunks)"))
                        .map_err(|_| String::new())?,
                };
                match to {
                    Some(to) => {
                        td_alloc::push_in(
                            admission,
                            &mut patched.said,
                            td_alloc::format_in(
                                admission,
                                format_args!("updated {path}{hunks} and moved it to {to}"),
                            )
                            .map_err(|_| String::new())?,
                        )
                        .map_err(|_| String::new())?;
                        td_alloc::push_in(admission, &mut patched.digests, (path, None))
                            .map_err(|_| String::new())?;
                        td_alloc::push_in(
                            admission,
                            &mut patched.digests,
                            (
                                td_alloc::string_in(admission, to).map_err(|_| String::new())?,
                                Some(hash_text(admission, text.as_bytes())?),
                            ),
                        )
                        .map_err(|_| String::new())?;
                    }
                    None => {
                        td_alloc::push_in(
                            admission,
                            &mut patched.said,
                            td_alloc::format_in(admission, format_args!("updated {path}{hunks}"))
                                .map_err(|_| String::new())?,
                        )
                        .map_err(|_| String::new())?;
                        td_alloc::push_in(
                            admission,
                            &mut patched.digests,
                            (path, Some(hash_text(admission, text.as_bytes())?)),
                        )
                        .map_err(|_| String::new())?;
                    }
                }
            }
            (Op::Add { .. }, _) => {}
        }
        td_alloc::push_in(admission, &mut landings, landing).map_err(|_| String::new())?;
    }
    let path_bytes = landings
        .iter()
        .map(|landing| match landing {
            Landing::Move { at, to, .. } => to
                .as_os_str()
                .len()
                .saturating_add(at.as_os_str().len().max(to.as_os_str().len())),
            Landing::Add { at, .. } | Landing::Update { at, .. } | Landing::Delete { at } => {
                at.as_os_str().len()
            }
        })
        .max()
        .unwrap_or(0);
    let completed_length = patched
        .said
        .iter()
        .try_fold(0usize, |n, s| n.checked_add(s.len())?.checked_add(2))
        .ok_or_else(String::new)?;
    let mut space = diagnostic_space(admission, path_bytes, completed_length)?;

    let parent = |space: &mut String, at: &Path| match at.parent() {
        Some(parent) => fs::create_dir_all(parent).map_err(|e| {
            mutation_error(admission, space, format_args!("{}: {e}", parent.display()))
        }),
        None => Ok(()),
    };
    for (index, landing) in landings.into_iter().enumerate() {
        let landed = match &landing {
            Landing::Add { at, text } => {
                let shown = at.display();
                parent(&mut space, at)
                    .and_then(|()| put(&mut space, admission, at, &shown, text.as_bytes(), None))
            }
            Landing::Delete { at } => fs::remove_file(at).map_err(|e| {
                mutation_error(admission, &mut space, format_args!("{}: {e}", at.display()))
            }),
            Landing::Update { at, text, target } => {
                target.write(at, text.as_bytes()).map_err(|e| {
                    mutation_error(admission, &mut space, format_args!("{}: {e}", at.display()))
                })
            }
            Landing::Move { at, to, text, mode } => {
                let shown = to.display();
                parent(&mut space, to).and_then(|()| {
                    // Made with the source's mode, then given it past the
                    // umask, so it is never wider than it ends.
                    let made = OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .mode(*mode)
                        .custom_flags(O_NONBLOCK)
                        .open(to)
                        .map_err(|e| {
                            mutation_error(admission, &mut space, format_args!("{shown}: {e}"))
                        })?;
                    let moved = (&made)
                        .write_all(text.as_bytes())
                        .and_then(|()| made.set_permissions(fs::Permissions::from_mode(*mode)))
                        .and_then(|()| made.sync_all())
                        .map_err(|e| (to, e))
                        .and_then(|()| fs::remove_file(at).map_err(|e| (at, e)));
                    moved.map_err(|(path, cause)| match fs::remove_file(to) {
                        Ok(()) => mutation_error(
                            admission,
                            &mut space,
                            format_args!("{}: {cause}; {shown} was not kept", path.display()),
                        ),
                        Err(left) => mutation_error(
                            admission,
                            &mut space,
                            format_args!(
                                "{}: {cause}; {shown} was left as written ({left})",
                                path.display()
                            ),
                        ),
                    })
                })
            }
        };
        if let Err(mut detail) = landed {
            if index == 0 {
                return Err(detail);
            }
            // Keep room for every landed path even if a later editor adds a
            // longer failure message than the currently bounded one.
            if td_alloc::reserve_string_in(
                admission,
                &mut detail,
                completed_length.saturating_add(64),
            )
            .is_err()
            {
                detail.clear();
                td_alloc::push_str_in(admission, &mut detail, "file operation failed; verify the destination and temporary files before retrying").map_err(|_| String::new())?;
            }
            let mut append = |part: &str| {
                td_alloc::push_str_in(admission, &mut detail, part).map_err(|_| String::new())
            };
            append("; before it the patch ")?;
            for (i, action) in patched.said.iter().take(index).enumerate() {
                if i != 0 {
                    append(", ")?;
                }
                append(action)?;
            }
            append(", and no later file was changed")?;
            return Err(detail);
        }
    }
    Ok(patched)
}

/// `glob`: the files under `base` whose path relative to it matches
/// `pattern`, sorted, at most `MAX_GLOB`. `*` and `?` match within a
/// path segment, `**` any number of segments, `[...]` a class, and
/// `{a,b}` either. `.git` directories are not entered, nor are links to
/// directories followed.
pub fn glob(pattern: &str, base: &Path) -> Result<Globbed, String> {
    let shown = base.display().to_string();
    if pattern.is_empty() {
        return Err("`pattern` is empty".into());
    }
    if pattern.len() > MAX_PATTERN {
        return Err(format!(
            "`pattern` is {} bytes, past {MAX_PATTERN}",
            pattern.len()
        ));
    }
    // Expansion recurses once a group, so groups are bounded.
    if pattern.matches('{').count() > MAX_GROUPS {
        return Err(format!("`pattern` has more than {MAX_GROUPS} `{{` groups"));
    }
    if pattern.starts_with('/') {
        return Err(format!(
            "`pattern` is {pattern:?}; it is matched under `path` ({shown}), so give it relative, such as **/*.rs"
        ));
    }
    match fs::metadata(base) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return Err(format!("{shown} is not a directory")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(format!("{shown} does not exist"))
        }
        Err(e) => return Err(format!("{shown}: {e}")),
    }
    let patterns: Vec<Vec<String>> = expand(pattern)?
        .iter()
        .map(|p| {
            p.split('/')
                .filter(|s| !s.is_empty())
                .map(String::from)
                .collect()
        })
        .collect();
    let mut found = Globbed::default();
    let mut visits = 0usize;
    let mut stack = vec![(base.to_path_buf(), Vec::<String>::new())];
    while let Some((dir, rel)) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            visits = visits.saturating_add(1);
            if visits > MAX_GLOB_VISITS {
                found.more = true;
                stack.clear();
                break;
            }
            let Some(name) = entry.file_name().to_str().map(String::from) else {
                continue;
            };
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let mut path = rel.clone();
            path.push(name.clone());
            if kind.is_dir() {
                if name != ".git" {
                    stack.push((entry.path(), path));
                }
                continue;
            }
            let segments: Vec<&str> = path.iter().map(String::as_str).collect();
            if patterns.iter().any(|p| {
                let p: Vec<&str> = p.iter().map(String::as_str).collect();
                matches_path(&p, &segments)
            }) {
                found.paths.push(entry.path().display().to_string());
            }
        }
    }
    found.paths.sort();
    if found.paths.len() > MAX_GLOB {
        found.paths.truncate(MAX_GLOB);
        found.more = true;
    }
    Ok(found)
}

/// The patterns a `{a,b}` group stands for, groups nested and in series.
pub(crate) fn expand(pattern: &str) -> Result<Vec<String>, String> {
    if pattern.len() > MAX_PATTERN || pattern.bytes().filter(|b| *b == b'{').count() > MAX_GROUPS {
        return Err("glob filter exceeds its pattern or brace-group limit".into());
    }
    let Some(open) = pattern.find('{') else {
        return Ok(vec![pattern.to_string()]);
    };
    let mut depth = 0usize;
    let mut close = None;
    let mut commas = Vec::new();
    for (at, c) in pattern.char_indices().skip_while(|(at, _)| *at < open) {
        match c {
            '{' => depth += 1,
            '}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    close = Some(at);
                    break;
                }
            }
            ',' if depth == 1 => commas.push(at),
            _ => {}
        }
    }
    let close = close.ok_or_else(|| format!("`pattern` {pattern:?} has a `{{` with no `}}`"))?;
    let head = pattern.get(..open).unwrap_or_default();
    let tail = pattern.get(close + 1..).unwrap_or_default();
    let mut bounds = vec![open];
    bounds.extend(commas);
    bounds.push(close);
    let mut out = Vec::new();
    for pair in bounds.windows(2) {
        let (Some(&from), Some(&to)) = (pair.first(), pair.get(1)) else {
            continue;
        };
        let choice = pattern.get(from + 1..to).unwrap_or_default();
        for expanded in expand(&format!("{head}{choice}{tail}"))? {
            if out.len() >= 64 {
                return Err(format!(
                    "`pattern` {pattern:?} expands to more than 64 patterns"
                ));
            }
            out.push(expanded);
        }
    }
    Ok(out)
}

/// Whether path segments match pattern segments, `**` standing for any
/// number of them.
fn matches_path(pattern: &[&str], path: &[&str]) -> bool {
    wildcard(
        pattern,
        path,
        |p| *p == "**",
        |p, segment| {
            let p: Vec<char> = p.first()?.chars().collect();
            let s: Vec<char> = segment.chars().collect();
            matches_segment(&p, &s).then_some(1)
        },
    )
}

/// Whether one segment matches: `*` any run, `?` one character, and
/// `[...]` a class (`!` or `^` first negates, `a-z` a range). A leading
/// dot is matched only by a dot, as a shell does.
fn matches_segment(pattern: &[char], name: &[char]) -> bool {
    if name.first() == Some(&'.') && pattern.first() != Some(&'.') {
        return false;
    }
    wildcard(
        pattern,
        name,
        |p| *p == '*',
        |rest, c| match rest.split_first() {
            Some(('?', _)) => Some(1),
            Some(('[', after)) => match class(after) {
                Some((members, negate, used)) => {
                    (member(members, *c) != negate).then_some(used.saturating_add(1))
                }
                None => (*c == '[').then_some(1),
            },
            Some((p, _)) => (p == c).then_some(1),
            None => None,
        },
    )
}

/// Matches `items` against `pattern`, where `star(p)` marks a pattern
/// element that takes any run of items and `one(rest, item)` says how
/// many pattern elements, from the head of `rest`, take one item.
/// Backtracking to the last star alone suffices, so a match takes at
/// most the product of the two lengths, never an exponential search.
fn wildcard<P, I>(
    pattern: &[P],
    items: &[I],
    star: impl Fn(&P) -> bool,
    one: impl Fn(&[P], &I) -> Option<usize>,
) -> bool {
    let (mut p, mut i) = (0usize, 0usize);
    let mut last: Option<(usize, usize)> = None;
    while let Some(item) = items.get(i) {
        let rest = pattern.get(p..).unwrap_or_default();
        if rest.first().is_some_and(&star) {
            last = Some((p.saturating_add(1), i));
            p = p.saturating_add(1);
            continue;
        }
        match (one(rest, item), last) {
            (Some(used), _) => {
                p = p.saturating_add(used);
                i = i.saturating_add(1);
            }
            (None, Some((after, from))) => {
                p = after;
                i = from.saturating_add(1);
                last = Some((after, i));
            }
            (None, None) => return false,
        }
    }
    pattern.get(p..).unwrap_or_default().iter().all(star)
}

/// A `[...]` class after its `[`: its members, whether it is negated,
/// and how many characters it takes through its `]`; none when there is
/// no `]`, so the `[` is literal. A `]` first is a member, not the end.
fn class(pattern: &[char]) -> Option<(&[char], bool, usize)> {
    let (negate, body, skip) = match pattern.split_first() {
        Some(('!' | '^', rest)) => (true, rest, 1),
        _ => (false, pattern, 0),
    };
    let end = body.iter().skip(1).position(|c| *c == ']')? + 1;
    Some((body.get(..end)?, negate, skip + end + 1))
}

/// Whether `c` is one of a class's members, `a-z` a range.
fn member(members: &[char], c: char) -> bool {
    let mut at = 0usize;
    while let Some(&m) = members.get(at) {
        if let (Some('-'), Some(&hi)) = (members.get(at + 1), members.get(at + 2)) {
            if (m..=hi).contains(&c) {
                return true;
            }
            at += 3;
            continue;
        }
        if m == c {
            return true;
        }
        at += 1;
    }
    false
}

#[cfg(test)]
pub(crate) mod tests {
    #![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]
    use super::*;
    static UNLIMITED: td_alloc::Alloc = td_alloc::Alloc::UNLIMITED;
    use std::process::Command;

    fn read(path: &Path, offset: Option<u64>, limit: Option<u64>) -> Result<View, String> {
        super::read(path, offset, limit, &AtomicBool::new(false))
    }

    struct Dir(td_fs::TempDir);
    impl Dir {
        fn new(tag: &str) -> Self {
            Self(shm(&format!("td-agent-files-{tag}")).unwrap())
        }
        fn file(&self, rel: &str, content: &[u8]) -> PathBuf {
            let path = self.0.path().join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, content).unwrap();
            path
        }
    }

    /// A tree under /dev/shm (TESTING.md, "Synced fixture state on a loaded
    /// host"). Every write, edit and patch syncs while it holds
    /// `MUTATIONS`, which all of this binary's tests share, so one on a
    /// loaded disk holds the rest, the tool host's 20-second calls among
    /// them.
    pub(crate) fn shm(tag: &str) -> std::io::Result<td_fs::TempDir> {
        td_fs::TempDir::new_in(Path::new("/dev/shm"), tag)
    }

    #[test]
    fn a_relative_path_is_refused_naming_the_worktrees() {
        let roots = [PathBuf::from("/w/a"), PathBuf::from("/w/b")];
        assert_eq!(
            absolute("/w/a/x", "path", &roots).unwrap(),
            PathBuf::from("/w/a/x")
        );
        let e = absolute("src/x.rs", "path", &roots).unwrap_err();
        assert!(e.contains("relative") && e.contains("/w/a, /w/b"), "{e}");
        assert!(absolute("", "path", &roots).unwrap_err().contains("empty"));
    }

    #[test]
    fn a_read_is_numbered_bounded_and_carries_the_whole_digest() {
        let dir = Dir::new("read");
        let text: String = (1..=2500).map(|n| format!("line {n}\n")).collect();
        let path = dir.file("a.txt", text.as_bytes());
        let whole = digest(text.as_bytes());
        let first = read(&path, None, None).unwrap();
        assert_eq!((first.first, first.last, first.total), (1, 2000, 2500));
        assert!(first.text.starts_with("     1\tline 1\n"));
        assert_eq!(first.digest, whole);
        assert_eq!(first.next(), Some(2001));
        assert!(first
            .render("/a")
            .contains("lines 1-2000 of 2500; read on with offset 2001"));
        let rest = read(&path, Some(2001), Some(10)).unwrap();
        assert_eq!((rest.first, rest.last), (2001, 2010));
        assert!(rest.text.starts_with("  2001\tline 2001\n"));
        assert_eq!(rest.digest, whole, "a partial read has the whole digest");
        let end = read(&path, Some(2495), None).unwrap();
        assert_eq!((end.last, end.next()), (2500, None));
        let past = read(&path, Some(3000), None).unwrap();
        assert!(past.text.is_empty());
        assert!(past.render("/a").contains("past its end"));
    }

    #[test]
    fn a_read_stops_at_its_byte_bound_and_cuts_long_lines() {
        let dir = Dir::new("bytes");
        let long = "x".repeat(MAX_LINE_CHARS + 5);
        let text: String = (0..200).map(|_| format!("{long}\n")).collect();
        let path = dir.file("wide.txt", text.as_bytes());
        let view = read(&path, None, None).unwrap();
        assert!(view.text.len() <= MAX_READ_BYTES);
        assert!(view.last < 200 && view.next().is_some());
        assert!(view.text.contains("[... 5 more characters]"));
        assert!(view.notes.iter().any(|n| n.contains("are cut")));
    }

    #[test]
    fn binary_empty_missing_and_directories_are_said() {
        let dir = Dir::new("kinds");
        let bin = dir.file("b.bin", b"\x7fELF\x00\x01\x02\n");
        let view = read(&bin, None, None).unwrap();
        assert!(view.text.is_empty());
        assert!(view.render("/b").contains("binary file of 8 bytes"));
        assert_eq!(view.digest, digest(b"\x7fELF\x00\x01\x02\n"));
        let empty = dir.file("e.txt", b"");
        assert!(read(&empty, None, None)
            .unwrap()
            .render("/e")
            .contains("is empty"));
        let latin = dir.file("l.txt", b"caf\xe9\n");
        let view = read(&latin, None, None).unwrap();
        assert!(view.text.contains("caf\u{fffd}"));
        assert!(view.notes.iter().any(|n| n.contains("not UTF-8")));
        assert!(read(&dir.0.path().join("none"), None, None)
            .unwrap_err()
            .contains("does not exist"));
        assert!(read(dir.0.path(), None, None)
            .unwrap_err()
            .contains("glob lists a directory"));
    }

    #[test]
    fn file_mutations_refuse_before_changing_contents() -> std::io::Result<()> {
        let dir = shm("agent-file-allowance")?;
        let file = dir.path().join("new");
        assert!(write(&td_alloc::Alloc::new(0), &file, "one one", None).is_err());
        assert!(!file.exists());
        let missing = dir.join("parent/child");
        assert!(write(&td_alloc::Alloc::new(1), &missing, "x", None).is_err());
        assert!(!dir.join("parent").exists());
        let made = write(&UNLIMITED, &file, "one one", None).unwrap();
        for limit in 0..=2 {
            let result = write(
                &td_alloc::Alloc::new(limit),
                &file,
                if limit < 2 { "refused" } else { "one one" },
                Some(&made.digest),
            );
            assert_eq!(result.is_ok(), limit == 2);
            assert_eq!(fs::read(&file)?, b"one one");
        }
        let mut attempts = 0;
        loop {
            match edit(
                &td_alloc::Alloc::new(attempts),
                &file,
                "one",
                "longer",
                true,
                Some(&made.digest),
            ) {
                Ok(result) => {
                    assert!(attempts > 0);
                    assert_eq!(result.replaced, 2);
                    assert_eq!(fs::read(&file)?, b"longer longer");
                    break;
                }
                Err(error) => {
                    assert!(error.is_empty(), "{error}");
                    assert_eq!(fs::read(&file)?, b"one one");
                }
            }
            attempts += 1;
            assert!(attempts < 16);
        }
        let parsed = crate::patch::parse(
                "*** Begin Patch\n*** Add File: a\n+x\n*** Update File: new\n-longer longer\n+y\n*** End Patch\n",
            )
            .unwrap();
        let resolve = |name: &str| Ok(dir.path().join(name));
        for attempts in 0..96 {
            let observed = [(String::from("new"), digest(b"longer longer"))];
            match patch(
                &td_alloc::Alloc::new(attempts),
                &parsed,
                &observed,
                &resolve,
            ) {
                Ok(result) => {
                    assert!(attempts > 0);
                    assert_eq!(result.said.len(), 2);
                    assert_eq!(fs::read(dir.path().join("a"))?, b"x\n");
                    assert_eq!(fs::read(&file)?, b"y");
                    return Ok(());
                }
                Err(error) => {
                    assert!(error.is_empty(), "{error}");
                    assert!(!dir.path().join("a").exists());
                    assert_eq!(fs::read(&file)?, b"longer longer");
                }
            }
        }
        panic!("two-file patch never admitted");
    }

    #[test]
    fn a_partly_completed_patch_reports_its_committed_paths() -> std::io::Result<()> {
        let root = shm("partial-patch-credit")?;
        let parsed = crate::patch::parse(
            "*** Begin Patch\n*** Add File: a\n+x\n*** Add File: a/child\n+y\n*** End Patch\n",
        )
        .unwrap();
        // Resolve the short tool path through more than 512 bytes of parents.
        let mut base = root.path().to_path_buf();
        for _ in 0..4 {
            base.push("d".repeat(180));
        }
        fs::create_dir_all(&base)?;
        let resolve = |name: &str| Ok(base.join(name));
        for attempts in 0..96 {
            let error = patch(&td_alloc::Alloc::new(attempts), &parsed, &[], &resolve).unwrap_err();
            if base.join("a").exists() {
                assert_eq!(fs::read(base.join("a"))?, b"x\n");
                assert!(!base.join("a/child").exists());
                assert!(error.contains(base.join("a").to_str().unwrap()), "{error}");
                assert!(
                    error.contains(
                        "before it the patch added a (1 lines), and no later file was changed"
                    ),
                    "{error}"
                );
                return Ok(());
            }
            assert!(error.is_empty(), "{error}");
        }
        panic!("no partial publication observed");
    }

    #[test]
    fn editing_reads_multiple_chunks_under_one_allowance() -> std::io::Result<()> {
        let root = shm("file-edit-chunks")?;
        let path = root.join("file");
        let before = "a".repeat(8192 * 2 + 1);
        fs::write(&path, &before)?;
        let replaced = edit(
            &td_alloc::Alloc::new(8),
            &path,
            "a",
            "bb",
            true,
            Some(&digest(before.as_bytes())),
        )
        .unwrap();
        assert_eq!(replaced.replaced, before.len());
        assert_eq!(fs::read(path)?, vec![b'b'; before.len() * 2]);
        Ok(())
    }

    #[test]
    fn a_patch_refuses_an_unreplaceable_update_before_deleting_anything() -> std::io::Result<()> {
        let dir = shm("patch-hardlink")?;
        let keep = dir.path().join("keep");
        let shared = dir.path().join("shared");
        fs::write(&keep, b"keep")?;
        fs::write(&shared, b"old\n")?;
        fs::hard_link(&shared, dir.path().join("alias"))?;
        let patch_text = format!("*** Begin Patch\n*** Delete File: {}\n*** Update File: {}\n-old\n+new\n*** End Patch\n", keep.display(), shared.display());
        let expected = [
            (keep.display().to_string(), digest(b"keep")),
            (shared.display().to_string(), digest(b"old\n")),
        ];
        let parsed = crate::patch::parse(&patch_text).unwrap();
        let err = patch(&UNLIMITED, &parsed, &expected, &|p| Ok(PathBuf::from(p))).unwrap_err();
        assert!(err.contains("one link"), "{err}");
        assert_eq!(fs::read(keep)?, b"keep");
        Ok(())
    }

    #[test]
    fn edits_preserve_symlinks_and_refuse_to_split_hard_links() -> std::io::Result<()> {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let directory = shm("agent-safe-edit")?;
        let path = directory.path().join("script");
        let link = directory.path().join("link");
        let alias = directory.path().join("alias");
        fs::write(&path, b"old")?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o750))?;
        std::os::unix::fs::symlink(&path, &link)?;
        fs::hard_link(&path, &alias)?;
        let before = fs::metadata(&path)?;
        assert!(write(&UNLIMITED, &link, "new", Some(&digest(b"old"))).is_err());
        assert_eq!(fs::read(&alias)?, b"old");
        assert_eq!(fs::metadata(&path)?.ino(), before.ino());
        fs::remove_file(&alias)?;
        edit(
            &UNLIMITED,
            &link,
            "old",
            "new",
            false,
            Some(&digest(b"old")),
        )
        .unwrap();
        assert!(fs::symlink_metadata(&link)?.is_symlink());
        assert_eq!(fs::read(&path)?, b"new");
        let after = fs::metadata(&path)?;
        assert_eq!(
            (after.uid(), after.gid(), after.mode()),
            (before.uid(), before.gid(), before.mode())
        );
        Ok(())
    }

    #[test]
    fn a_replacement_requires_all_32_digest_bytes_in_lowercase() {
        let mut digest = [0; 32];
        digest[0] = 0xab;
        let canonical = td_encoding::hex(&digest);
        unchanged(&td_alloc::Alloc::new(0), "file", &digest, Some(&canonical)).unwrap();
        for bad in [
            canonical[..62].to_owned(),
            canonical.to_uppercase(),
            format!("{canonical}00"),
            format!("{}0z", &canonical[..62]),
            format!("{}01", &canonical[..62]),
        ] {
            let error = unchanged(&UNLIMITED, "file", &digest, Some(&bad)).unwrap_err();
            assert!(error.contains("changed since"), "{bad}: {error}");
        }
    }

    #[test]
    fn a_write_creates_freely_and_replaces_only_what_was_read() {
        let dir = Dir::new("write");
        let path = dir.0.path().join("new/deep/f.txt");
        let made = write(&UNLIMITED, &path, "one\n", None).unwrap();
        assert!(made.created);
        assert_eq!(fs::read_to_string(&path).unwrap(), "one\n");
        // Unread, it is not replaced.
        let e = write(&UNLIMITED, &path, "two\n", None).unwrap_err();
        assert!(e.contains("has not read it"), "{e}");
        // Read, or written by this conversation, it is.
        let replaced = write(&UNLIMITED, &path, "two\n", Some(&made.digest)).unwrap();
        assert!(!replaced.created);
        assert_eq!(replaced.digest, digest(b"two\n"));
        // Changed since, it is not.
        fs::write(&path, "someone else\n").unwrap();
        let e = write(&UNLIMITED, &path, "three\n", Some(&replaced.digest)).unwrap_err();
        assert!(e.contains("changed since"), "{e}");
        let now = read(&path, None, None).unwrap().digest;
        write(&UNLIMITED, &path, "three\n", Some(&now)).unwrap();
        assert!(write(&UNLIMITED, dir.0.path(), "x", None)
            .unwrap_err()
            .contains("is a directory"));
    }

    /// `apply_patch` over real files: every file checked before any is
    /// written, each changed one read first, an added one new, and the
    /// digests it leaves the files' own.
    #[test]
    fn a_patch_checks_every_file_before_writing_any() {
        let dir = Dir::new("patch");
        let a = dir.file("a.rs", b"fn a() {}\nfn b() {}\n");
        let b = dir.file("b.rs", b"one\ntwo\n");
        let gone = dir.file("gone.txt", b"bye\n");
        let shown = |p: &Path| p.display().to_string();
        let resolve = |path: &str| Ok(PathBuf::from(path));
        let seen_a = read(&a, None, None).unwrap().digest;
        let seen_b = read(&b, None, None).unwrap().digest;
        let seen_gone = read(&gone, None, None).unwrap().digest;
        let text = format!(
            "*** Begin Patch\n*** Update File: {}\n-fn a() {{}}\n+fn z() {{}}\n*** Update File: {}\n*** Move to: {}/moved/b.rs\n one\n-two\n+2\n*** Add File: {}/new.txt\n+hello\n*** Delete File: {}\n*** End Patch\n",
            shown(&a),
            shown(&b),
            shown(dir.0.path()),
            shown(dir.0.path()),
            shown(&gone)
        );
        let parsed = crate::patch::parse(&text).unwrap();
        let all = vec![
            (shown(&a), seen_a.clone()),
            (shown(&b), seen_b.clone()),
            (shown(&gone), seen_gone.clone()),
        ];
        // b unread: nothing is written, a included.
        let e = patch(&UNLIMITED, &parsed, &all[..1], &resolve).unwrap_err();
        assert!(e.contains("has not read it") && e.contains("b.rs"), "{e}");
        assert_eq!(fs::read_to_string(&a).unwrap(), "fn a() {}\nfn b() {}\n");
        // A hunk that does not match leaves every file as it was.
        let wrong = text.replace("-two", "-three");
        let e = patch(
            &UNLIMITED,
            &crate::patch::parse(&wrong).unwrap(),
            &all,
            &resolve,
        )
        .unwrap_err();
        assert!(e.contains("were not found"), "{e}");
        assert_eq!(fs::read_to_string(&a).unwrap(), "fn a() {}\nfn b() {}\n");
        assert!(gone.exists() && !dir.0.path().join("new.txt").exists());
        let done = patch(&UNLIMITED, &parsed, &all, &resolve).unwrap();
        assert_eq!(fs::read_to_string(&a).unwrap(), "fn z() {}\nfn b() {}\n");
        let moved = dir.0.path().join("moved/b.rs");
        assert_eq!(fs::read_to_string(&moved).unwrap(), "one\n2\n");
        assert!(!b.exists() && !gone.exists());
        assert_eq!(
            fs::read_to_string(dir.0.path().join("new.txt")).unwrap(),
            "hello\n"
        );
        assert_eq!(
            done.digests,
            vec![
                (shown(&a), Some(digest_file(&a).unwrap())),
                (shown(&b), None),
                (shown(&moved), Some(digest_file(&moved).unwrap())),
                (
                    format!("{}/new.txt", shown(dir.0.path())),
                    Some(digest_file(&dir.0.path().join("new.txt")).unwrap())
                ),
                (shown(&gone), None),
            ]
        );
        assert_eq!(done.said.len(), 4, "{:?}", done.said);
        // Adding a file that exists, or moving onto one, is refused; so is
        // a stale digest.
        let again = patch(
            &UNLIMITED,
            &crate::patch::parse(&format!(
                "*** Begin Patch\n*** Add File: {}\n+x\n*** End Patch\n",
                shown(&a)
            ))
            .unwrap(),
            &[],
            &resolve,
        )
        .unwrap_err();
        assert!(again.contains("exists"), "{again}");
        let stale = patch(
            &UNLIMITED,
            &crate::patch::parse(&format!(
                "*** Begin Patch\n*** Update File: {}\n-fn b() {{}}\n+fn c() {{}}\n*** End Patch\n",
                shown(&a)
            ))
            .unwrap(),
            &[(shown(&a), seen_a)],
            &resolve,
        )
        .unwrap_err();
        assert!(stale.contains("changed since"), "{stale}");
    }

    /// A move keeps the file's mode and is taken back when its source
    /// stays; a link is not moved or deleted; two names of one file, and a
    /// file that cannot be written, are found before anything lands; a
    /// delete reads no text.
    #[test]
    fn a_patch_keeps_modes_and_refuses_what_it_cannot_finish() {
        use std::os::unix::fs::PermissionsExt;
        let dir = Dir::new("patch-edges");
        let shown = |p: &Path| p.display().to_string();
        let resolve = |path: &str| Ok(PathBuf::from(path));
        let seen = |p: &Path| (shown(p), read(p, None, None).unwrap().digest);
        let run = |text: String, expected: &[(String, String)]| {
            patch(
                &UNLIMITED,
                &crate::patch::parse(&text).unwrap(),
                expected,
                &resolve,
            )
        };

        // Set-id bits are not carried to the new content.
        let script = dir.file("run.sh", b"echo a\n");
        fs::set_permissions(&script, fs::Permissions::from_mode(0o4750)).unwrap();
        let to = dir.0.path().join("bin/run.sh");
        run(
            format!(
                "*** Begin Patch\n*** Update File: {}\n*** Move to: {}\n-echo a\n+echo b\n*** End Patch\n",
                shown(&script),
                shown(&to)
            ),
            &[seen(&script)],
        )
        .unwrap();
        assert_eq!(
            fs::metadata(&to).unwrap().permissions().mode() & 0o7777,
            0o750
        );
        assert_eq!(fs::read_to_string(&to).unwrap(), "echo b\n");

        // A link is neither deleted nor moved; it is updated through, as
        // edit_file writes.
        let target = dir.file("target.txt", b"t\n");
        let link = dir.0.path().join("link.txt");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let e = run(
            format!(
                "*** Begin Patch\n*** Delete File: {}\n*** End Patch\n",
                shown(&link)
            ),
            &[seen(&link)],
        )
        .unwrap_err();
        assert!(e.contains("symbolic link"), "{e}");
        // Two names of one file, by a link.
        let e = run(
            format!(
                "*** Begin Patch\n*** Update File: {}\n-t\n+u\n*** Update File: {}\n-t\n+v\n*** End Patch\n",
                shown(&target),
                shown(&link)
            ),
            &[seen(&target), seen(&link)],
        )
        .unwrap_err();
        assert!(e.contains("second name"), "{e}");
        assert_eq!(fs::read_to_string(&target).unwrap(), "t\n");

        // A file that cannot be written is found before the first lands.
        let first = dir.file("first.txt", b"1\n");
        let locked = dir.file("locked.txt", b"2\n");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o444)).unwrap();
        let writable = fs::OpenOptions::new().write(true).open(&locked).is_ok();
        if !writable {
            let e = run(
                format!(
                    "*** Begin Patch\n*** Update File: {}\n-1\n+one\n*** Update File: {}\n-2\n+two\n*** End Patch\n",
                    shown(&first),
                    shown(&locked)
                ),
                &[seen(&first), seen(&locked)],
            )
            .unwrap_err();
            assert!(e.contains("cannot be written"), "{e}");
            assert_eq!(fs::read_to_string(&first).unwrap(), "1\n");
        }

        // A move whose source cannot be removed keeps no copy.
        let fixed = dir.0.path().join("fixed");
        fs::create_dir(&fixed).unwrap();
        let held = fixed.join("held.txt");
        fs::write(&held, "h\n").unwrap();
        let expected = [seen(&held)];
        fs::set_permissions(&fixed, fs::Permissions::from_mode(0o555)).unwrap();
        // Root writes the directory anyway, and then there is nothing to see.
        let removable = fs::File::create(fixed.join("probe")).is_ok();
        let away = dir.0.path().join("away.txt");
        if !removable {
            let e = run(
                format!(
                    "*** Begin Patch\n*** Update File: {}\n*** Move to: {}\n-h\n+H\n*** End Patch\n",
                    shown(&held),
                    shown(&away)
                ),
                &expected,
            )
            .unwrap_err();
            assert!(e.contains("was not kept"), "{e}");
            assert!(!away.exists() && held.exists());
        }
        fs::set_permissions(&fixed, fs::Permissions::from_mode(0o755)).unwrap();

        // A file read-only to its owner is deleted as `rm` would, its
        // directory being writable.
        let kept = dir.file("kept.txt", b"k\n");
        fs::set_permissions(&kept, fs::Permissions::from_mode(0o444)).unwrap();
        run(
            format!(
                "*** Begin Patch\n*** Delete File: {}\n*** End Patch\n",
                shown(&kept)
            ),
            &[seen(&kept)],
        )
        .unwrap();
        assert!(!kept.exists());

        // A delete reads no text: a large or binary file goes too.
        let binary = dir.file("blob.bin", b"\xff\x00\xfe");
        let digest = digest_file(&binary).unwrap();
        run(
            format!(
                "*** Begin Patch\n*** Delete File: {}\n*** End Patch\n",
                shown(&binary)
            ),
            &[(shown(&binary), digest)],
        )
        .unwrap();
        assert!(!binary.exists());
    }

    #[test]
    fn an_edit_is_exact_unique_and_read_first() {
        let dir = Dir::new("edit");
        let path = dir.file("e.rs", b"fn a() {}\nfn b() {}\nfn b() {}\n");
        let seen = read(&path, None, None).unwrap().digest;
        assert!(edit(&UNLIMITED, &path, "fn a", "fn z", false, None)
            .unwrap_err()
            .contains("has not read it"));
        let e = edit(&UNLIMITED, &path, "fn q", "fn z", false, Some(&seen)).unwrap_err();
        assert!(e.contains("is not in") && e.contains("exactly"), "{e}");
        let e = edit(
            &UNLIMITED,
            &path,
            "fn b() {}",
            "fn c() {}",
            false,
            Some(&seen),
        )
        .unwrap_err();
        assert!(
            e.contains("occurs 2 times") && e.contains("replace_all"),
            "{e}"
        );
        assert!(edit(&UNLIMITED, &path, "", "x", false, Some(&seen))
            .unwrap_err()
            .contains("empty"));
        assert!(edit(&UNLIMITED, &path, "a", "a", false, Some(&seen))
            .unwrap_err()
            .contains("the same"));
        let one = edit(
            &UNLIMITED,
            &path,
            "fn a() {}",
            "fn z() {}",
            false,
            Some(&seen),
        )
        .unwrap();
        assert_eq!(one.replaced, 1);
        let all = edit(
            &UNLIMITED,
            &path,
            "fn b() {}",
            "fn c() {}",
            true,
            Some(&one.digest),
        )
        .unwrap();
        assert_eq!(all.replaced, 2);
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "fn z() {}\nfn c() {}\nfn c() {}\n"
        );
        assert_eq!(all.digest, digest_file(&path).unwrap());
        // A stale digest is refused.
        assert!(edit(&UNLIMITED, &path, "fn z", "fn y", false, Some(&seen))
            .unwrap_err()
            .contains("changed since"));
        let bin = dir.file("b.bin", b"\xff\xfe");
        let d = digest(b"\xff\xfe");
        assert!(edit(&UNLIMITED, &bin, "a", "b", false, Some(&d))
            .unwrap_err()
            .contains("not UTF-8"));
    }

    #[test]
    fn a_glob_matches_segments_sorted_and_skips_git() {
        let dir = Dir::new("glob");
        for rel in [
            "src/main.rs",
            "src/a/b.rs",
            "src/a/b.txt",
            "Cargo.toml",
            ".hidden.rs",
            ".git/config.rs",
            "x[1].rs",
        ] {
            dir.file(rel, b"");
        }
        let names = |pattern: &str| -> Vec<String> {
            glob(pattern, dir.0.path())
                .unwrap()
                .paths
                .iter()
                .map(|p| {
                    p.strip_prefix(&format!("{}/", dir.0.path().display()))
                        .unwrap()
                        .to_string()
                })
                .collect()
        };
        assert_eq!(names("**/*.rs"), ["src/a/b.rs", "src/main.rs", "x[1].rs"]);
        assert_eq!(names("src/*.rs"), ["src/main.rs"]);
        assert_eq!(names("**/*.{rs,toml}").len(), 4);
        assert_eq!(names("src/?/b.[rt]*"), ["src/a/b.rs", "src/a/b.txt"]);
        assert_eq!(names("src/a/b.[!r]*"), ["src/a/b.txt"]);
        assert_eq!(names(".*.rs"), [".hidden.rs"]);
        assert_eq!(names("*.toml"), ["Cargo.toml"]);
        assert!(glob("/abs/*", dir.0.path())
            .unwrap_err()
            .contains("relative"));
        assert!(glob("{a,b", dir.0.path()).unwrap_err().contains("no `}`"));
        assert!(glob("*", &dir.0.path().join("Cargo.toml"))
            .unwrap_err()
            .contains("not a directory"));
    }

    #[test]
    fn matching_is_never_exponential() {
        let name: Vec<char> = "a".repeat(250).chars().collect();
        let pattern: Vec<char> = "*a".repeat(30).chars().chain(['b']).collect();
        let started = std::time::Instant::now();
        assert!(!matches_segment(&pattern, &name));
        let deep: Vec<&str> = std::iter::repeat_n("d", 200).collect();
        let stars: Vec<&str> = std::iter::repeat_n("**", 30).chain(["x"]).collect();
        assert!(!matches_path(&stars, &deep));
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
        let p = |s: &str| s.chars().collect::<Vec<_>>();
        assert!(matches_segment(&p("*.r?"), &p("main.rs")));
        assert!(matches_segment(&p("a*b*c"), &p("aXbYbZc")));
        assert!(!matches_segment(&p("a*b*c"), &p("aXbYbZ")));
        assert!(matches_segment(&p("[]x]*"), &p("]q")));
        assert!(matches_segment(&p("[!a-c]"), &p("d")));
        assert!(matches_segment(&p("x[1"), &p("x[1")));
        assert!(matches_path(&["**"], &[]));
        assert!(matches_path(&["a", "**", "b"], &["a", "b"]));
        assert!(matches_path(&["a", "**", "b"], &["a", "x", "y", "b"]));
        assert!(!matches_path(&["a", "**", "b"], &["a", "x", "c"]));
    }

    #[test]
    fn lines_are_split_across_chunks_and_kept_bounded() {
        let dir = Dir::new("chunks");
        // A CRLF split by the 64 KiB chunk boundary, and a last line with
        // no newline.
        let mut text = "x".repeat(64 * 1024 - 1);
        text.push_str("\r\nsecond\r\nlast");
        let path = dir.file("crlf.txt", text.as_bytes());
        let view = read(&path, Some(2), None).unwrap();
        assert_eq!(view.text, "     2\tsecond\n     3\tlast\n");
        let view = read(&path, None, Some(1)).unwrap();
        assert!(
            view.text.ends_with("x [... 63535 more characters]\n"),
            "{}",
            view.text
        );
        assert_eq!(view.total, 3);
        // One long line of two-byte characters, never held whole.
        let wide = "\u{e9}".repeat(1_000_000);
        let path = dir.file("wide.txt", wide.as_bytes());
        let view = read(&path, None, None).unwrap();
        assert!(
            view.text.ends_with(" [... 998000 more characters]\n"),
            "{}",
            view.text.len()
        );
        assert!(view.notes.iter().all(|n| !n.contains("not UTF-8")));
        assert_eq!(view.digest, digest(wide.as_bytes()));
    }

    #[test]
    fn devices_and_fifos_are_refused_and_reads_cancel() {
        for verb in ["read_file", "edit_file"] {
            let e = match verb {
                "read_file" => read(Path::new("/dev/zero"), None, None).unwrap_err(),
                _ => edit(
                    &UNLIMITED,
                    Path::new("/dev/zero"),
                    "a",
                    "b",
                    false,
                    Some("x"),
                )
                .unwrap_err(),
            };
            assert!(e.contains("not a regular file"), "{verb}: {e}");
        }
        let dir = Dir::new("fifo");
        let fifo = dir.0.path().join("f");
        let made = Command::new("mkfifo").arg(&fifo).status().unwrap();
        assert!(made.success());
        assert!(read(&fifo, None, None)
            .unwrap_err()
            .contains("not a regular file"));
        assert!(write(&UNLIMITED, &fifo, "x", Some("x"))
            .unwrap_err()
            .contains("not a regular file"));
        let path = dir.file("a.txt", b"a\n");
        let e = super::read(&path, None, None, &AtomicBool::new(true)).unwrap_err();
        assert!(e.contains("interrupted"), "{e}");
    }

    #[test]
    fn replacements_of_one_read_do_not_both_land() {
        let dir = Dir::new("race");
        let path = dir.file("a.txt", b"zero\n");
        let seen = digest(b"zero\n");
        let results: Vec<Result<Written, String>> = std::thread::scope(|scope| {
            let calls: Vec<_> = (0..8)
                .map(|n| {
                    let (path, seen) = (&path, &seen);
                    scope.spawn(move || write(&UNLIMITED, path, &format!("{n}\n"), Some(seen)))
                })
                .collect();
            calls.into_iter().map(|c| c.join().unwrap()).collect()
        });
        assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
        // Creation is exclusive: one of two makers of a new file wins.
        let dangling = dir.0.path().join("dangling");
        std::os::unix::fs::symlink(dir.0.path().join("nowhere"), &dangling).unwrap();
        assert!(write(&UNLIMITED, &dangling, "x", None)
            .unwrap_err()
            .contains("link to nothing"));
        let fresh = dir.0.path().join("new.txt");
        let made: Vec<_> = std::thread::scope(|scope| {
            let calls: Vec<_> = (0..4)
                .map(|n| {
                    let fresh = &fresh;
                    scope.spawn(move || write(&UNLIMITED, fresh, &format!("{n}"), None))
                })
                .collect();
            calls.into_iter().map(|c| c.join().unwrap()).collect()
        });
        assert_eq!(made.iter().filter(|r| r.is_ok()).count(), 1);
    }

    #[test]
    fn a_glob_pattern_is_bounded() {
        let dir = Dir::new("nest");
        let nested = format!("{}a{}", "{".repeat(2500), "}".repeat(2500));
        assert!(glob(&nested, dir.0.path())
            .unwrap_err()
            .contains("bytes, past"));
        let groups = "{a}".repeat(MAX_GROUPS + 1);
        assert!(glob(&groups, dir.0.path()).unwrap_err().contains("groups"));
        assert!(glob(&"{a}".repeat(MAX_GROUPS), dir.0.path()).is_ok());
        assert_eq!(
            expand("{a,{b,c}}{1,2}").unwrap(),
            ["a1", "a2", "b1", "b2", "c1", "c2"]
        );
        assert!(expand("{a,b}{a,b}{a,b}{a,b}{a,b}{a,b}{a,b}")
            .unwrap_err()
            .contains("more than 64"));
    }

    #[test]
    fn a_glob_is_capped() {
        let dir = Dir::new("cap");
        for n in 0..(MAX_GLOB + 3) {
            dir.file(&format!("f{n:05}.txt"), b"");
        }
        let found = glob("*.txt", dir.0.path()).unwrap();
        assert_eq!(found.paths.len(), MAX_GLOB);
        assert!(found.more);
        assert!(found.paths.windows(2).all(|w| w[0] < w[1]));
    }
}
