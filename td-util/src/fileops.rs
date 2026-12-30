//! File commands share native path parsing and retain raw Unix path bytes.
use crate::allocation::{self, Alloc};
use crate::pathnames::strip_slashes;
use crate::sys;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::fs::Metadata;
use std::fs::{FileTimes, OpenOptions};
use std::io::{self, ErrorKind, Write};
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::symlink;
use std::os::unix::fs::MetadataExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
pub(super) type Status = Result<u8, String>;

pub(super) struct Options<'a> {
    flags: u128,
    reflink: Reflink,
    remove: bool,
    pub value: Option<&'a OsStr>,
    pub paths: Vec<&'a Path>,
}

impl Options<'_> {
    fn recursive_copy(&self) -> bool {
        self.has(b'a') || self.has(b'r') || self.has(b'R')
    }

    pub fn has(&self, flag: u8) -> bool {
        self.flags & (1 << flag) != 0
    }
}

pub(super) fn invalid(a: &Alloc, msg: impl std::fmt::Display) -> String {
    allocation::format_in(a, format_args!("{msg}")).unwrap_or_else(|_| report_out_of_memory())
}

fn report_out_of_memory() -> String {
    crate::emit_err("td-util: out of memory\n");
    String::new()
}

// A mode operand may start with '-'. No option takes that byte as
// its argument flag.
pub(super) const CHMOD_MODE: u8 = b'-';

pub(super) fn options<'a>(
    a: &Alloc,
    args: &'a [OsString],
    allowed: &str,
    value: u8,
) -> Result<Options<'a>, String> {
    let mut opt = Options {
        flags: 0,
        reflink: Reflink::Auto,
        remove: false,
        value: None,
        paths: Vec::new(),
    };
    let mut args = args.iter();
    let mut end = false;
    while let Some(arg) = args.next() {
        let bytes = arg.as_bytes();
        // In chmod's mode position, -x and -w,... are operands.
        let minus_mode = value == CHMOD_MODE
            && opt.paths.is_empty()
            && matches!(
                bytes,
                [
                    b'-',
                    b'r' | b'w' | b'x' | b'X' | b's' | b't' | b'u' | b'g' | b'o' | b'0'
                        ..=b'7' | b'+' | b'=' | b',',
                    ..
                ]
            );
        if end || minus_mode || !bytes.starts_with(b"-") || bytes == b"-" {
            allocation::push_in(a, &mut opt.paths, Path::new(arg))
                .map_err(|_| report_out_of_memory())?;
            continue;
        }
        if bytes == b"--" {
            end = true;
            continue;
        }
        if allowed == COPY_FLAGS {
            match bytes {
                b"--reflink=always" | b"--reflink" => {
                    opt.reflink = Reflink::Always;
                    continue;
                }
                b"--reflink=auto" => {
                    opt.reflink = Reflink::Auto;
                    continue;
                }
                b"--reflink=never" => {
                    opt.reflink = Reflink::Never;
                    continue;
                }
                b"--remove-destination" => {
                    opt.remove = true;
                    continue;
                }
                _ => {}
            }
        }
        if let Some(v) = match value {
            b'd' => bytes.strip_prefix(b"--max-depth="),
            b'c' => bytes.strip_prefix(b"--format="),
            b'm' => bytes.strip_prefix(b"--mode="),
            _ => None,
        } {
            opt.flags |= 1 << value;
            opt.value = Some(OsStr::from_bytes(v));
            continue;
        }
        let flags = match bytes {
            b"--one-file-system" if value == b'd' => b"x".as_slice(),
            b"--max-depth" if value == b'd' => b"d",
            b"--archive" if allowed == COPY_FLAGS => b"a".as_slice(),
            b"--no-dereference" if allowed == COPY_FLAGS => b"P",
            b"--preserve" if allowed == COPY_FLAGS => b"p",
            b"--recursive" if allowed.contains('R') => b"R".as_slice(),
            b"--parents" if matches!(allowed, "pm" | "p") => b"p",
            b"--directory" if allowed == "mDdTp" => b"d",
            b"--preserve-timestamps" if allowed == "mDdTp" => b"p",
            b"--force" if matches!(allowed, "frRd" | "fT" | "sfnT" | COPY_FLAGS) => b"f",
            b"--no-target-directory" if allowed.contains('T') => b"T",
            b"--symbolic" if allowed == "sfnT" => b"s",
            b"--mode" if value == b'm' => b"m",
            b"--format" if value == b'c' => b"c",
            b"--no-dereference" if allowed == "sfnT" => b"n",
            b"--no-dereference" if allowed == "Rh" => b"h",
            _ => bytes.get(1..).unwrap_or_default(),
        };
        for (i, &flag) in flags.iter().enumerate() {
            if !flag.is_ascii() || !allowed.as_bytes().contains(&flag) {
                return Err(invalid(a, format_args!("unknown option {}", arg.display())));
            }
            // du -b selects apparent sizes as well as a display unit.
            if value == b'd' && b"bhkm".contains(&flag) {
                opt.flags &= !((1u128 << b'h') | (1u128 << b'k') | (1u128 << b'm'));
            }
            opt.flags |= 1 << flag;
            if flag == value {
                let rest = flags.get(i + 1..).unwrap_or_default();
                opt.value = Some(if rest.is_empty() {
                    args.next()
                        .ok_or_else(|| invalid(a, "missing option argument"))?
                        .as_os_str()
                } else {
                    OsStr::from_bytes(rest)
                });
                break;
            }
        }
    }
    Ok(opt)
}

pub(super) fn each(
    paths: &[&Path],
    name: &str,
    mut action: impl FnMut(&Path) -> io::Result<()>,
) -> Status {
    let mut status = 0;
    for path in paths {
        if let Err(e) = action(path) {
            let _ = writeln!(io::stderr().lock(), "{name}: {}: {e}", path.display());
            status = 1;
        }
    }
    Ok(status)
}

use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::Path;

fn mode(a: &Alloc, opt: &Options<'_>) -> Result<Option<u32>, String> {
    opt.value
        .map(|v| octal_mode(v).ok_or_else(|| invalid(a, "invalid octal mode")))
        .transpose()
}

// chmod accepts at most four digits and formats its own errors. Only
// hand it a validated permission word, without redundant leading zeros.
fn octal_mode(value: &OsStr) -> Option<u32> {
    let spec = value.to_str()?;
    if spec.is_empty() || !spec.bytes().all(|c| matches!(c, b'0'..=b'7')) {
        return None;
    }
    let digits = spec.trim_start_matches('0');
    if digits.len() > 4 {
        return None;
    }
    crate::fileattr::parse_mode(if digits.is_empty() { "0" } else { digits }).ok()
}

// Walk the original prefixes so an intervening '..' resolves through any
// symlink just as it would during a single kernel lookup.
fn make_parents(path: &Path) -> io::Result<()> {
    let bytes = path.as_os_str().as_bytes();
    for (i, &c) in bytes.iter().enumerate() {
        if c != b'/' || i == 0 || bytes.get(i - 1) == Some(&b'/') {
            continue;
        }
        let prefix = Path::new(OsStr::from_bytes(
            bytes.get(..i).ok_or(ErrorKind::InvalidInput)?,
        ));
        if prefix.is_dir() {
            continue;
        }
        match fs::create_dir(prefix) {
            Ok(()) => {
                let permissions = fs::metadata(prefix)?.permissions();
                if permissions.mode() & 0o300 != 0o300 {
                    fs::set_permissions(
                        prefix,
                        fs::Permissions::from_mode(permissions.mode() | 0o300),
                    )?;
                }
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists && prefix.is_dir() => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn make_dir(p: &Path, parents: bool, mode: Option<u32>) -> io::Result<()> {
    let p = if parents {
        if p.is_dir() {
            return Ok(());
        }
        let path = p.components().as_path();
        make_parents(path)?;
        path
    } else {
        p
    };
    match fs::DirBuilder::new().mode(mode.unwrap_or(0o777)).create(p) {
        Ok(()) => {
            if let Some(m) = mode {
                fs::set_permissions(p, fs::Permissions::from_mode(m))
            } else {
                Ok(())
            }
        }
        Err(e) if parents && e.kind() == ErrorKind::AlreadyExists && p.is_dir() => Ok(()),
        Err(e) => Err(e),
    }
}

pub fn mkdir(a: &Alloc, args: &[OsString]) -> Status {
    if let Some(info) = crate::text::info(args, "mkdir", "[-p] [-m MODE] DIR...") {
        return info;
    }
    let parsed = options(a, args, "pm", b'm').and_then(|opt| mode(a, &opt).map(|mode| (opt, mode)));
    let (opt, mode) = match parsed {
        Ok(config) => config,
        Err(msg) => {
            if !msg.is_empty() {
                let _ = writeln!(io::stderr().lock(), "mkdir: {msg}");
            }
            return Ok(1);
        }
    };
    if opt.paths.is_empty() {
        crate::emit_err("mkdir: usage: mkdir [-p] [-m MODE] DIR...\n");
        return Ok(1);
    }
    each(&opt.paths, "mkdir", |p| make_dir(p, opt.has(b'p'), mode))
}

pub fn rmdir(a: &Alloc, args: &[OsString]) -> Status {
    if let Some(info) = crate::text::info(args, "rmdir", "[-p] DIR...") {
        return info;
    }
    let opt = options(a, args, "p", 0)?;
    if opt.paths.is_empty() {
        return Err(invalid(a, "usage: rmdir [-p] DIR..."));
    }
    each(&opt.paths, "rmdir", |p| {
        for dir in p.ancestors() {
            if dir.as_os_str().is_empty() && dir != p {
                break;
            }
            fs::remove_dir(dir)?;
            if !opt.has(b'p') {
                break;
            }
        }
        Ok(())
    })
}

fn removal_target(p: &Path, recursive: bool) -> io::Result<Metadata> {
    // Keep a trailing slash from turning a link into its target.
    let raw = p.as_os_str().as_bytes();
    let tail = raw.rsplit(|b| *b == b'/').find(|s| !s.is_empty());
    if matches!(tail, Some(b"." | b"..")) || (tail.is_none() && !raw.is_empty()) {
        return Err(ErrorKind::InvalidInput.into());
    }
    let m = fs::symlink_metadata(p)?;
    if m.is_dir() && recursive {
        if same(&m, &fs::metadata("/")?) {
            return Err(ErrorKind::PermissionDenied.into());
        }
        if raw.ends_with(b"/") {
            let end = raw
                .iter()
                .rposition(|b| *b != b'/')
                .ok_or(ErrorKind::InvalidInput)?;
            if fs::symlink_metadata(OsStr::from_bytes(
                raw.get(..=end).ok_or(ErrorKind::InvalidInput)?,
            ))?
            .is_symlink()
            {
                return Err(ErrorKind::NotADirectory.into());
            }
        }
    }
    Ok(m)
}

pub fn rm(a: &Alloc, args: &[OsString]) -> Status {
    if let Some(info) = crate::text::info(args, "rm", "[-frRd] PATH...") {
        return info;
    }
    let opt = options(a, args, "frRd", 0)?;
    let force = opt.has(b'f');
    let recursive = opt.has(b'r') || opt.has(b'R');
    if opt.paths.is_empty() && !force {
        return Err(invalid(a, "usage: rm [-frRd] PATH..."));
    }
    each(&opt.paths, "rm", |p| {
        let result = removal_target(p, recursive).and_then(|m| {
            if m.is_dir() && recursive {
                fs::remove_dir_all(p)
            } else if m.is_dir() && opt.has(b'd') {
                fs::remove_dir(p)
            } else {
                fs::remove_file(p)
            }
        });
        match result {
            Err(e) if force && e.kind() == ErrorKind::NotFound => Ok(()),
            other => other,
        }
    })
}

fn same(x: &Metadata, y: &Metadata) -> bool {
    x.dev() == y.dev() && x.ino() == y.ino()
}

pub fn touch(a: &Alloc, args: &[OsString]) -> Status {
    if let Some(info) = crate::text::info(args, "touch", "[-acm] [-r REFERENCE] FILE...") {
        return info;
    }
    let opt = match options(a, args, "acmr", b'r') {
        Ok(opt) => opt,
        Err(msg) => {
            if !msg.is_empty() {
                let _ = writeln!(io::stderr().lock(), "touch: {msg}");
            }
            return Ok(1);
        }
    };
    if opt.paths.is_empty() {
        crate::emit_err("usage: touch [-acm] [-r REFERENCE] FILE...\n");
        return Ok(1);
    }
    let reference = match opt.value {
        None => None,
        Some(path) => match fs::metadata(path) {
            Ok(meta) => Some(meta),
            Err(e) => {
                let _ = writeln!(io::stderr().lock(), "touch: {}: {e}", path.display());
                return Ok(1);
            }
        },
    };
    let access = opt.has(b'a') || !opt.has(b'm');
    let modify = opt.has(b'm') || !opt.has(b'a');
    each(&opt.paths, "touch", |p| {
        match td_fs::touch_path(p, reference.as_ref(), access, modify) {
            Err(e) if e.kind() == ErrorKind::NotFound => {
                if opt.has(b'c') {
                    return Ok(());
                }
            }
            result => return result,
        }
        const O_NONBLOCK: i32 = 0o4000;
        const O_NOCTTY: i32 = 0o400;
        let file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .custom_flags(O_NONBLOCK | O_NOCTTY)
            .open(p)?;
        if let Some(meta) = &reference {
            let mut times = FileTimes::new();
            if access {
                times = times.set_accessed(meta.accessed()?);
            }
            if modify {
                times = times.set_modified(meta.modified()?);
            }
            file.set_times(times)?;
        }
        Ok(())
    })
}

fn oom(_: allocation::Error) -> io::Error {
    ErrorKind::OutOfMemory.into()
}

pub(super) fn child(a: &Alloc, dir: &Path, name: &OsStr) -> io::Result<PathBuf> {
    let base = dir.as_os_str().as_bytes();
    let slash = !base.is_empty() && !base.ends_with(b"/");
    let len = base
        .len()
        .checked_add(usize::from(slash))
        .and_then(|n| n.checked_add(name.len()))
        .ok_or(ErrorKind::OutOfMemory)?;
    let mut raw = allocation::with_capacity_in(a, len).map_err(oom)?;
    allocation::extend_from_slice_in(a, &mut raw, base).map_err(oom)?;
    if slash {
        allocation::push_in(a, &mut raw, b'/').map_err(oom)?;
    }
    allocation::extend_from_slice_in(a, &mut raw, name.as_bytes()).map_err(oom)?;
    Ok(OsString::from_vec(raw).into())
}

fn write_path(out: &mut impl Write, path: &Path, end: &[u8]) -> io::Result<()> {
    out.write_all(path.as_os_str().as_bytes())?;
    out.write_all(end)
}

fn temp_letter(byte: u8) -> Option<u8> {
    // Reject the two spare six-bit values to keep each letter equally likely.
    b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789"
        .get(usize::from(byte & 63))
        .copied()
}

fn fill_template(bytes: &mut [u8]) -> crate::text::Work {
    let mut pool = [0; 64];
    let mut slots = bytes.iter_mut();
    while slots.len() != 0 {
        td_primitives::random::fill(&mut pool)
            .map_err(|_| crate::text::Error::Usage("entropy unavailable"))?;
        for letter in pool.iter().copied().filter_map(temp_letter) {
            let Some(slot) = slots.next() else {
                break;
            };
            *slot = letter;
        }
    }
    Ok(())
}

fn create_temp(a: &Alloc, opt: &Options<'_>, out: &mut impl Write) -> crate::text::Work {
    use crate::text::Error::Usage;
    if opt.paths.len() > 1 {
        return Err(Usage("usage: mktemp [-d] [-p DIR] [TEMPLATE]"));
    }
    let template = opt
        .paths
        .first()
        .copied()
        .unwrap_or(Path::new("tmp.XXXXXXXXXX"));
    if opt.value.is_some() && template.is_absolute() {
        return Err(Usage("absolute template with -p"));
    }
    let name = template.as_os_str();
    let n = name
        .as_bytes()
        .iter()
        .rev()
        .take_while(|&&b| b == b'X')
        .count();
    if n < 3 {
        return Err(Usage("template must end in at least three X characters"));
    }
    let env;
    let root = match opt.value {
        Some(dir) if !dir.is_empty() => Path::new(dir),
        None if !opt.paths.is_empty() => Path::new(""),
        _ => {
            env = std::env::var_os("TMPDIR");
            env.as_deref()
                .filter(|p| !p.is_empty())
                .map(Path::new)
                .unwrap_or(Path::new("/tmp"))
        }
    };
    let mut raw = child(a, root, name)?.into_os_string().into_vec();
    let offset = raw.len().saturating_sub(n);
    for _ in 0..1024 {
        let end = raw.get_mut(offset..).ok_or(Usage("bad template"))?;
        fill_template(end)?;
        let path = Path::new(OsStr::from_bytes(&raw));
        let result = if opt.has(b'd') {
            fs::DirBuilder::new().mode(0o700).create(path)
        } else {
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(path)
                .map(drop)
        };
        match result {
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.into()),
            Ok(()) => {
                write_path(out, path, b"\n")?;
                out.flush()?;
                return Ok(());
            }
        }
    }
    Err(Usage("could not reserve a unique temporary name"))
}

pub fn mktemp(a: &Alloc, args: &[OsString]) -> Status {
    if let Some(info) = crate::text::info(args, "mktemp", "[-d] [-p DIR] [TEMPLATE]") {
        return info;
    }
    let opt = match options(a, args, "dp", b'p') {
        Ok(opt) => opt,
        Err(message) => {
            if !message.is_empty() {
                let _ = writeln!(io::stderr().lock(), "mktemp: {message}");
            }
            return Ok(1);
        }
    };
    match create_temp(a, &opt, &mut io::stdout().lock()) {
        Ok(()) => Ok(0),
        Err(e) => {
            let _ = writeln!(io::stderr().lock(), "mktemp: {e}");
            Ok(1)
        }
    }
}

// uutils gives -e precedence over -m and -f regardless of flag order.
#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
enum LinkMode {
    Stored,
    Canonical,
    Missing,
    Existing,
}

// Resolve one component at a time. A missing parent can be cancelled by
// ".." in -m mode, after which later symlinks must be followed again.
fn canonical(a: &Alloc, path: &Path, mode: LinkMode) -> io::Result<PathBuf> {
    use std::path::Component;

    let missing = mode == LinkMode::Missing;
    // Components normalizes these suffixes away before the metadata check.
    let requires_directory = |p: &Path| {
        let raw = p.as_os_str().as_bytes();
        raw.ends_with(b"/") || raw.ends_with(b"/.")
    };
    let mut must_be_dir = requires_directory(path);
    if path.as_os_str().is_empty() {
        return Err(ErrorKind::NotFound.into());
    }
    let mut current = if path.is_absolute() {
        PathBuf::new()
    } else {
        std::env::current_dir()?
    };
    let mut pending = child(a, Path::new(""), path.as_os_str())?;
    'resolve: for _ in 0..=40 {
        let mut parts = pending.components();
        while let Some(part) = parts.next() {
            let name = match part {
                Component::CurDir => continue,
                Component::ParentDir => {
                    current.pop();
                    continue;
                }
                Component::RootDir => {
                    current = child(a, Path::new(""), part.as_os_str())?;
                    continue;
                }
                Component::Normal(name) => name,
                Component::Prefix(_) => return Err(ErrorKind::InvalidInput.into()),
            };
            let next = child(a, &current, name)?;
            let rest = parts.as_path().as_os_str();
            match fs::symlink_metadata(&next) {
                Ok(meta) if meta.is_symlink() => {
                    let target = fs::read_link(&next)?;
                    pending = if rest.is_empty() {
                        must_be_dir |= requires_directory(&target);
                        target
                    } else {
                        child(a, &target, rest)?
                    };
                    continue 'resolve;
                }
                Ok(meta) => {
                    if !missing && !meta.is_dir() && (!rest.is_empty() || must_be_dir) {
                        return Err(ErrorKind::NotADirectory.into());
                    }
                }
                Err(e)
                    if e.kind() == ErrorKind::NotFound
                        && (missing || mode == LinkMode::Canonical && rest.is_empty()) => {}
                Err(e) if missing && e.kind() == ErrorKind::NotADirectory => {}
                Err(e) => return Err(e),
            }
            current = next;
        }
        return Ok(current);
    }
    Err(io::Error::from_raw_os_error(40)) // Linux ELOOP
}

pub fn readlink(a: &Alloc, args: &[OsString]) -> Status {
    if let Some(info) = crate::text::info(args, "readlink", "[-efmnqsvz] PATH...") {
        return info;
    }
    let mut paths = Vec::new();
    let mut mode = LinkMode::Stored;
    let mut verbose = false;
    let (mut no_newline, mut zero, mut end) = (false, false, false);
    for arg in args {
        let bytes = arg.as_bytes();
        if end || !bytes.starts_with(b"-") || bytes == b"-" {
            if allocation::push_in(a, &mut paths, Path::new(arg)).is_err() {
                crate::emit_err("readlink: out of memory\n");
                return Ok(1);
            }
            continue;
        }
        let flags = match bytes {
            b"--" => {
                end = true;
                continue;
            }
            b"--canonicalize" => b"f".as_slice(),
            b"--canonicalize-existing" => b"e",
            b"--canonicalize-missing" => b"m",
            b"--no-newline" => b"n",
            b"--zero" => b"z",
            b"--quiet" | b"--silent" => b"q",
            b"--verbose" => b"v",
            _ => bytes.get(1..).unwrap_or_default(),
        };
        for flag in flags {
            match flag {
                b'e' => mode = LinkMode::Existing,
                b'f' => mode = mode.max(LinkMode::Canonical),
                b'm' => mode = mode.max(LinkMode::Missing),
                b'q' | b's' => verbose = false,
                b'v' => verbose = true,
                b'n' => no_newline = true,
                b'z' => zero = true,
                _ => {
                    let _ = writeln!(
                        io::stderr().lock(),
                        "readlink: unknown option {}",
                        arg.display()
                    );
                    return Ok(1);
                }
            }
        }
    }
    if paths.is_empty() {
        crate::emit_err("usage: readlink [-efmnqsvz] PATH...\n");
        return Ok(1);
    }
    if no_newline && paths.len() > 1 {
        crate::emit_err("readlink: ignoring --no-newline with multiple arguments\n");
        no_newline = false;
    }
    let term: &[u8] = if no_newline {
        b""
    } else if zero {
        b"\0"
    } else {
        b"\n"
    };
    crate::text::run("readlink", |mut out| {
        let mut status = 0;
        for p in paths {
            let result = if mode == LinkMode::Stored {
                fs::read_link(p)
            } else {
                canonical(a, p, mode)
            };
            match result {
                Ok(path) => write_path(&mut out, &path, term)?,
                Err(e) if e.kind() == ErrorKind::OutOfMemory => return Err(e.into()),
                Err(e) => {
                    if verbose {
                        let _ = writeln!(io::stderr().lock(), "readlink: {}: {e}", p.display());
                    }
                    status = 1;
                }
            }
        }
        Ok(status)
    })
}

fn targets(
    a: &Alloc,
    opt: &Options<'_>,
    mut action: impl FnMut(&Path, &Path) -> io::Result<()>,
) -> Status {
    let Some((&dest, sources)) = opt.paths.split_last() else {
        return Err(invalid(a, "missing source and destination"));
    };
    let into = !opt.has(b'T') && !(opt.has(b'n') && dest.is_symlink()) && dest.is_dir();
    if sources.is_empty() || (!into && sources.len() != 1) {
        return Err(invalid(a, "expected SOURCE DEST or SOURCE... DIRECTORY"));
    }
    let mut planned = Vec::new();
    if into {
        for &source in sources {
            // A trailing dot copies contents for this operand alone.
            let raw = strip_slashes(source.as_os_str().as_bytes());
            let target = if opt.recursive_copy() && (raw == b"." || raw.ends_with(b"/.")) {
                None
            } else {
                let Some(name) = source.file_name() else {
                    return Err(invalid(a, "missing final component"));
                };
                match child(a, dest, name) {
                    Ok(path) => Some(path),
                    Err(_) => {
                        crate::emit_err("td-util: out of memory\n");
                        return Ok(1);
                    }
                }
            };
            if allocation::push_in(a, &mut planned, target).is_err() {
                crate::emit_err("td-util: out of memory\n");
                return Ok(1);
            }
        }
    }
    let mut status = 0;
    for (index, &source) in sources.iter().enumerate() {
        let target = planned
            .get(index)
            .and_then(Option::as_deref)
            .unwrap_or(dest);
        if let Err(e) = action(source, target) {
            if e.kind() == ErrorKind::OutOfMemory {
                crate::emit_err("td-util: out of memory\n");
                return Ok(1);
            }
            let _ = writeln!(
                io::stderr().lock(),
                "{} -> {}: {e}",
                source.display(),
                target.display()
            );
            status = 1;
        }
    }
    Ok(status)
}

pub fn mv(a: &Alloc, args: &[OsString]) -> Status {
    if let Some(info) = crate::text::info(args, "mv", "[-fT] SOURCE... DEST") {
        return info;
    }
    let result = options(a, args, "fT", 0).and_then(|opt| {
        targets(a, &opt, |s, d| {
            let raw = strip_slashes(s.as_os_str().as_bytes());
            if raw == b"." || raw.ends_with(b"/.") || s.file_name().is_none() {
                return Err(ErrorKind::InvalidInput.into());
            }
            match fs::rename(s, d) {
                Err(e) if e.kind() == ErrorKind::CrossesDevices => crate::moves::across(a, s, d),
                other => other,
            }
        })
    });
    match result {
        Err(msg) => {
            if !msg.is_empty() {
                let _ = writeln!(io::stderr().lock(), "mv: {msg}");
            }
            Ok(1)
        }
        code => code,
    }
}

fn temporary(
    a: &Alloc,
    dest: &Path,
    mut make: impl FnMut(&Path) -> io::Result<()>,
) -> io::Result<()> {
    let parent = dest.parent().ok_or(ErrorKind::InvalidInput)?;
    for _ in 0..1024 {
        let mut token = [0u8; 8];
        td_primitives::random::fill(&mut token).map_err(|_| ErrorKind::Other)?;
        let mut buf = [0; 32];
        let name = allocation::format_into(
            &mut buf,
            format_args!(".td-util-{:016x}", u64::from_ne_bytes(token)),
        )
        .map_err(|_| ErrorKind::InvalidInput)?;
        let tmp = child(a, parent, OsStr::new(name))?;
        match make(&tmp) {
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
            Ok(()) => {
                if let Err(e) = fs::rename(&tmp, dest) {
                    let _ = fs::remove_file(tmp);
                    return Err(e);
                }
                return Ok(());
            }
        }
    }
    Err(ErrorKind::AlreadyExists.into())
}

fn replaces_source(a: &Alloc, src: &Path, dst: &Path, symbolic: bool) -> io::Result<bool> {
    let old = fs::symlink_metadata(dst)?;
    if !symbolic {
        // Renaming a hard link onto its own inode would leave the temporary name.
        return Ok(same(&fs::symlink_metadata(src)?, &old));
    }
    if old.is_symlink() {
        return Ok(false);
    }

    // The kernel interprets a relative symlink from the new link's directory.
    let relative;
    let target = if src.is_absolute() {
        src
    } else {
        let dir = dst.parent().ok_or(ErrorKind::InvalidInput)?;
        relative = child(a, dir, src.as_os_str())?;
        relative.as_path()
    };
    let source = match fs::metadata(target) {
        Ok(m) => m,
        Err(e) if e.kind() == ErrorKind::OutOfMemory => return Err(e),
        // A symbolic link need not resolve or even have a searchable target.
        Err(_) => return Ok(false),
    };
    if !same(&source, &old) {
        return Ok(false);
    }
    if old.nlink() == 1 {
        return Ok(true);
    }
    // A distinct hard link keeps the file alive, even in the same directory.
    let parent = |p: &Path| {
        let dir = p.parent().filter(|d| !d.as_os_str().is_empty());
        fs::metadata(dir.unwrap_or(Path::new(".")))
    };
    Ok(target.file_name() == dst.file_name() && same(&parent(target)?, &parent(dst)?))
}

pub fn ln(a: &Alloc, args: &[OsString]) -> Status {
    if let Some(info) = crate::text::info(args, "ln", "[-sfnT] TARGET... LINK") {
        return info;
    }
    let result = options(a, args, "sfnT", 0).and_then(|opt| {
        targets(a, &opt, |src, dst| {
            let make = |p: &Path| {
                if opt.has(b's') {
                    symlink(src, p)
                } else {
                    fs::hard_link(src, p)
                }
            };
            match make(dst) {
                Err(e) if e.kind() == ErrorKind::AlreadyExists && opt.has(b'f') => {
                    if replaces_source(a, src, dst, opt.has(b's'))? {
                        return Err(ErrorKind::InvalidInput.into());
                    }
                    temporary(a, dst, make)
                }
                other => other,
            }
        })
    });
    match result {
        Err(msg) => {
            if !msg.is_empty() {
                let _ = writeln!(io::stderr().lock(), "ln: {msg}");
            }
            Ok(1)
        }
        code => code,
    }
}

const COPY_FLAGS: &str = "arRpfTP";
#[derive(Clone, Copy, Eq, PartialEq)]
enum Reflink {
    Auto,
    Always,
    Never,
}

struct RegularCopy {
    input: File,
    meta: Metadata,
    preserve: bool,
    reflink: Reflink,
}

impl RegularCopy {
    const NONBLOCK_NOCTTY: i32 = 0o4000 | 0o400;
    const OUTPUT_FLAGS: i32 = 0o400000 | Self::NONBLOCK_NOCTTY; // O_NOFOLLOW

    fn open(src: &Path, preserve: bool, reflink: Reflink) -> io::Result<Self> {
        let input = OpenOptions::new()
            .read(true)
            .custom_flags(Self::NONBLOCK_NOCTTY)
            .open(src)?;
        let meta = input.metadata()?;
        if !meta.is_file() {
            return Err(ErrorKind::InvalidInput.into());
        }
        Ok(Self {
            input,
            meta,
            preserve,
            reflink,
        })
    }

    fn destination(&self, dst: &Path, exclusive: bool) -> io::Result<File> {
        // Refuse to redirect a write through a destination link, even in a tree.
        OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .create_new(exclusive)
            .mode(if exclusive {
                0o600
            } else {
                self.meta.mode() & 0o777
            })
            .custom_flags(Self::OUTPUT_FLAGS)
            .open(dst)
    }

    fn transfer(&mut self, mut out: File, mode: Option<u32>) -> io::Result<()> {
        // Never truncate before comparing opened descriptors, even for hard links.
        let target = out.metadata()?;
        if !target.is_file() || same(&target, &self.meta) {
            return Err(ErrorKind::InvalidInput.into());
        }
        out.set_len(0)?;
        let copied = match self.reflink {
            Reflink::Never => false,
            strategy => match sys::reflink(&out, &self.input) {
                Ok(()) => true,
                Err(e) if strategy == Reflink::Always => return Err(e),
                Err(_) => false,
            },
        };
        if !copied {
            io::copy(&mut self.input, &mut out)?;
        }
        if self.preserve {
            out.set_times(
                FileTimes::new()
                    .set_accessed(self.meta.accessed()?)
                    .set_modified(self.meta.modified()?),
            )?;
        }
        if let Some(bits) = mode.or_else(|| self.preserve.then_some(self.meta.mode() & 0o777)) {
            out.set_permissions(fs::Permissions::from_mode(bits))?;
        }
        Ok(())
    }

    fn write(&mut self, dst: &Path, mode: Option<u32>, exclusive: bool) -> io::Result<()> {
        let out = self.destination(dst, exclusive)?;
        let result = self.transfer(out, mode);
        if exclusive && result.is_err() {
            let _ = fs::remove_file(dst);
        }
        result
    }
}

fn regular(
    src: &Path,
    dst: &Path,
    mode: Option<u32>,
    preserve: bool,
    exclusive: bool,
    reflink: Reflink,
) -> io::Result<()> {
    RegularCopy::open(src, preserve, reflink)?.write(dst, mode, exclusive)
}

fn copy_entry(
    a: &Alloc,
    src: &Path,
    dst: &Path,
    meta: &Metadata,
    opt: &Options<'_>,
    mask: u32,
) -> io::Result<()> {
    let preserve = opt.has(b'a') || opt.has(b'p');
    let symbolic = meta.is_symlink() && (opt.recursive_copy() || opt.has(b'P'));
    let existing = match dst.symlink_metadata() {
        Ok(m) => Some(m),
        Err(e) if e.kind() == ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    if let Some(existing) = &existing {
        if same(existing, meta) {
            return Err(ErrorKind::InvalidInput.into());
        }
        if existing.is_dir() {
            return Err(ErrorKind::IsADirectory.into());
        }
    }
    if symbolic {
        let value = fs::read_link(src)?;
        if opt.remove || opt.has(b'f') {
            return temporary(a, dst, |tmp| symlink(&value, tmp));
        }
        return symlink(value, dst);
    }
    let replace = opt.remove || opt.reflink == Reflink::Always;
    if !replace && !opt.has(b'f') {
        return regular(src, dst, None, preserve, false, opt.reflink);
    }
    let mut copy = RegularCopy::open(src, preserve, opt.reflink)?;
    if existing.as_ref().is_some_and(|m| same(m, &copy.meta)) {
        return Err(ErrorKind::InvalidInput.into());
    }
    if !replace {
        // Force only retries a failed open. Never retry a partial transfer.
        match copy.destination(dst, false) {
            Ok(out) => return copy.transfer(out, None),
            Err(e)
                if existing.as_ref().is_some_and(|m| {
                    m.is_symlink() || (m.is_file() && e.kind() == ErrorKind::PermissionDenied)
                }) => {}
            Err(e) => return Err(e),
        }
    }
    let mut bits = copy.meta.mode() & 0o777 & !mask;
    if opt.reflink == Reflink::Always && !opt.remove {
        if let Some(target) = existing {
            // Staging cannot preserve a hard link. Verify writability without
            // creating or truncating the original before attempting FICLONE.
            if target.is_file() && target.nlink() == 1 {
                match OpenOptions::new()
                    .write(true)
                    .custom_flags(RegularCopy::OUTPUT_FLAGS)
                    .open(dst)
                {
                    Ok(file) => {
                        let opened = file.metadata()?;
                        if !same(&target, &opened) || opened.nlink() != 1 {
                            return Err(ErrorKind::InvalidInput.into());
                        }
                        if !preserve {
                            bits = opened.mode() & 0o777;
                        }
                    }
                    Err(e) if opt.has(b'f') && e.kind() == ErrorKind::PermissionDenied => {}
                    Err(e) => return Err(e),
                }
            } else if !target.is_symlink() || !opt.has(b'f') {
                return Err(ErrorKind::InvalidInput.into());
            }
        }
    }
    temporary(a, dst, |tmp| copy.write(tmp, Some(bits), true))
}

fn copy_tree(a: &Alloc, src: &Path, dst: &Path, opt: &Options<'_>) -> io::Result<()> {
    let preserve = opt.has(b'p') || opt.has(b'a');
    let mask = if preserve {
        0
    } else {
        crate::tar::process_umask()?
    };
    let root = src.canonicalize()?;
    // Resolve an existing ".." before considering the lexical parent.
    let resolved = match dst.canonicalize() {
        Ok(path) if path.starts_with(&root) => return Err(ErrorKind::InvalidInput.into()),
        Ok(path) => Some(path),
        Err(e) if e.kind() == ErrorKind::NotFound => {
            let parent = dst
                .parent()
                .filter(|s| !s.as_os_str().is_empty())
                .unwrap_or(Path::new("."));
            if parent.canonicalize()?.starts_with(&root) {
                return Err(ErrorKind::InvalidInput.into());
            }
            None
        }
        Err(e) => return Err(e),
    };
    // Only the caller's directory operand may be a link. A computed
    // destination like OUT/basename and all deeper entries stay no-follow.
    let dst = if opt.paths.last() == Some(&dst) {
        resolved.as_deref().unwrap_or(dst)
    } else {
        dst
    };
    let root_meta = fs::metadata(&root)?;
    // Post-order permissions keep new read-only directories writable during copy.
    enum Job {
        Enter(PathBuf, PathBuf),
        Finish(PathBuf, Metadata),
    }
    let owned = |p: &Path| child(a, Path::new(""), p.as_os_str());
    let mut jobs = Vec::new();
    allocation::push_in(a, &mut jobs, Job::Enter(owned(src)?, owned(dst)?)).map_err(oom)?;
    while let Some(job) = jobs.pop() {
        let (from, to) = match job {
            Job::Finish(dir, m) => {
                if preserve {
                    File::open(&dir)?.set_times(
                        FileTimes::new()
                            .set_accessed(m.accessed()?)
                            .set_modified(m.modified()?),
                    )?;
                }
                fs::set_permissions(dir, fs::Permissions::from_mode(m.mode() & 0o777 & !mask))?;
                continue;
            }
            Job::Enter(s, d) => (s, d),
        };
        let m = fs::symlink_metadata(&from)?;
        if m.is_dir() {
            let created = match fs::DirBuilder::new().mode(0o700).create(&to) {
                Ok(()) => true,
                Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                    let target = fs::symlink_metadata(&to)?;
                    if !target.is_dir() {
                        return Err(e);
                    }
                    // A copy to an ancestor can meet the source again deeper down.
                    if same(&target, &root_meta) {
                        return Err(ErrorKind::InvalidInput.into());
                    }
                    false
                }
                Err(e) => return Err(e),
            };
            if created || preserve {
                allocation::push_in(a, &mut jobs, Job::Finish(owned(&to)?, m)).map_err(oom)?;
            }
            for entry in fs::read_dir(from)? {
                let entry = entry?;
                let target = child(a, &to, &entry.file_name())?;
                allocation::push_in(a, &mut jobs, Job::Enter(entry.path(), target)).map_err(oom)?;
            }
        } else {
            copy_entry(a, &from, &to, &m, opt, mask)?;
        }
    }
    Ok(())
}

pub fn cp(a: &Alloc, args: &[OsString]) -> Status {
    if let Some(info) = crate::text::info(
        args,
        "cp",
        "[-arRpfTP] [--reflink=WHEN] [--remove-destination] SOURCE... DEST",
    ) {
        return info;
    }
    let result = options(a, args, COPY_FLAGS, 0).and_then(|opt| {
        targets(a, &opt, |src, dst| {
            let m = fs::symlink_metadata(src)?;
            if m.is_dir() {
                if !opt.recursive_copy() {
                    return Err(ErrorKind::IsADirectory.into());
                }
                return copy_tree(a, src, dst, &opt);
            }
            let mask = if !opt.has(b'p')
                && !opt.has(b'a')
                && (opt.remove || opt.has(b'f') || opt.reflink == Reflink::Always)
            {
                crate::tar::process_umask()?
            } else {
                0
            };
            copy_entry(a, src, dst, &m, &opt, mask)
        })
    });
    match result {
        Err(msg) => {
            if !msg.is_empty() {
                let _ = writeln!(io::stderr().lock(), "cp: {msg}");
            }
            Ok(1)
        }
        code => code,
    }
}

pub fn install(a: &Alloc, args: &[OsString]) -> Status {
    if let Some(info) = crate::text::info(args, "install", "[-dDpT] [-m MODE] SOURCE... DEST") {
        return info;
    }
    match install_paths(a, args) {
        Err(msg) => {
            if !msg.is_empty() {
                let _ = writeln!(io::stderr().lock(), "install: {msg}");
            }
            Ok(1)
        }
        status => status,
    }
}

fn install_paths(a: &Alloc, args: &[OsString]) -> Status {
    let opt = options(a, args, "mDdTp", b'm')?;
    let mode = mode(a, &opt)?.unwrap_or(0o755);
    if opt.has(b'd') {
        if opt.paths.is_empty() {
            return Err(invalid(a, "missing directory"));
        }
        return each(&opt.paths, "install", |p| {
            make_dir(p, true, Some(mode))?;
            fs::set_permissions(p, fs::Permissions::from_mode(mode))
        });
    }
    targets(a, &opt, |src, dst| {
        let input = fs::metadata(src)?;
        if !input.is_file() {
            return Err(ErrorKind::InvalidInput.into());
        }
        match fs::symlink_metadata(dst) {
            Ok(target) => {
                if same(&input, &target) || same(&fs::symlink_metadata(src)?, &target) {
                    return Err(ErrorKind::InvalidInput.into());
                }
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        temporary(a, dst, |tmp| {
            if opt.has(b'D') {
                if let Some(parent) = dst
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty() && !p.is_dir())
                {
                    const O_NONBLOCK: i32 = 0o4000;
                    const O_NOCTTY: i32 = 0o400;
                    let source = OpenOptions::new()
                        .read(true)
                        .custom_flags(O_NONBLOCK | O_NOCTTY)
                        .open(src)?;
                    if !same(&input, &source.metadata()?) {
                        return Err(ErrorKind::InvalidInput.into());
                    }
                    match make_dir(parent, true, Some(0o755)) {
                        Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                            return Err(ErrorKind::NotADirectory.into())
                        }
                        other => other?,
                    }
                }
            }
            regular(src, tmp, Some(mode), opt.has(b'p'), true, Reflink::Never)
        })
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn args(list: &[&str]) -> Vec<OsString> {
        list.iter().map(|a| OsString::from(*a)).collect()
    }

    #[test]
    fn readlink_reports_each_denied_path_reservation() {
        let dir = scratch("readlink-alloc");
        let link = dir.join("link");
        std::os::unix::fs::symlink("missing/leaf", &link).unwrap();
        let expected = dir.canonicalize().unwrap().join("missing/leaf");
        let resolve = |alloc: &Alloc| canonical(alloc, &link, LinkMode::Missing);
        for limit in 0.. {
            match resolve(&Alloc::new(limit)) {
                Err(e) => assert_eq!(e.kind(), ErrorKind::OutOfMemory),
                Ok(path) => {
                    assert!(limit > 0);
                    assert_eq!(path, expected);
                    break;
                }
            }
        }
        let unlimited = Alloc::UNLIMITED;
        assert_eq!(resolve(&unlimited).unwrap(), expected);

        assert_eq!(readlink(&Alloc::new(0), &[]), Ok(1));
        assert_eq!(readlink(&Alloc::new(0), &args(&["-Q"])), Ok(1));
        let operands = ["-m".into(), link.into_os_string()];
        for limit in 0.. {
            let result = readlink(&Alloc::new(limit), &operands);
            if result == Ok(0) {
                assert!(limit > 0);
                break;
            }
            assert_eq!(result, Ok(1));
        }
        assert_eq!(readlink(&unlimited, &operands), Ok(0));
    }

    fn scratch(tag: &str) -> td_fs::TempDir {
        td_fs::TempDir::new(tag).unwrap()
    }

    #[test]
    fn mktemp_alphabet_is_uniform_and_only_alphanumeric() {
        let mut counts = [0u8; 256];
        for letter in (0..=255).filter_map(temp_letter) {
            *counts.get_mut(usize::from(letter)).unwrap() += 1;
        }
        for (letter, count) in (0..=255u8).zip(counts) {
            assert_eq!(count, if letter.is_ascii_alphanumeric() { 4 } else { 0 });
        }
    }

    #[test]
    fn mktemp_refusal_never_creates_a_file() {
        for prefixed in [false, true] {
            let dir = scratch("mktemp-alloc");
            let operands = if prefixed {
                vec!["-p".into(), dir.as_os_str().into(), "test.XXXXXX".into()]
            } else {
                vec![dir.join("test.XXXXXX").into_os_string()]
            };
            let count = || fs::read_dir(&dir).unwrap().count();
            let mut attempts = 0;
            loop {
                match mktemp(&Alloc::new(attempts), &operands) {
                    Ok(1) => {
                        assert_eq!(count(), 0);
                        attempts += 1;
                        assert!(attempts <= 2);
                    }
                    status => {
                        assert_eq!(status, Ok(0));
                        assert!(attempts > 0);
                        assert_eq!(count(), 1);
                        break;
                    }
                }
            }
            let unlimited = Alloc::UNLIMITED;
            assert_eq!(mktemp(&unlimited, &operands), Ok(0));
            assert_eq!(count(), 2);
        }
    }

    /// `mkdir -p` is idempotent; a bare `mkdir` over an existing dir is not.
    #[test]
    fn mkdir_p_accepts_an_existing_directory() {
        let admission = Alloc::UNLIMITED;
        let d = scratch("mkdir");
        let nested = d.join("a/b/c");
        assert_eq!(
            mkdir(&admission, &args(&["-p", &nested.to_string_lossy()])),
            Ok(0)
        );
        assert!(nested.is_dir());
        assert_eq!(
            mkdir(&admission, &args(&["-p", &nested.to_string_lossy()])),
            Ok(0),
            "-p must be idempotent"
        );
        assert_eq!(
            mkdir(&admission, &args(&[&nested.to_string_lossy()])),
            Ok(1),
            "without -p it exists"
        );
    }
    /// A DANGLING symlink is removed, not silently left behind.
    ///
    /// This is the case that separates `symlink_metadata` from `metadata`, and the
    /// symlink-to-a-live-directory test below does NOT: `remove_dir_all` already
    /// refuses to follow a top-level symlink, so that one passes either way. With
    /// `metadata` a dangling link reports NotFound, `-f` swallows it, and `rm -rf`
    /// returns 0 having removed nothing.
    #[test]
    fn rm_r_removes_a_dangling_symlink() {
        let admission = Alloc::UNLIMITED;
        let d = scratch("rm-dangling");
        let link = d.join("dangling");
        std::os::unix::fs::symlink(d.join("was-never-here"), &link).unwrap();
        assert_eq!(
            rm(&admission, &args(&["-rf", &link.to_string_lossy()])),
            Ok(0)
        );
        assert!(
            std::fs::symlink_metadata(&link).is_err(),
            "the dangling link survived a successful rm -rf"
        );
    }

    /// An EMPTY directory still needs -r.
    ///
    /// `remove_dir` would quietly succeed here and make `rm` and `rmdir` the same
    /// command; coreutils and busybox both refuse. The -r test below uses a
    /// NON-empty directory, so it cannot see this.
    #[test]
    fn rm_refuses_an_empty_directory_without_r() {
        let admission = Alloc::UNLIMITED;
        let d = scratch("rm-empty");
        let sub = d.join("empty");
        std::fs::create_dir_all(&sub).unwrap();
        assert_eq!(
            rm(&admission, &args(&["-f", &sub.to_string_lossy()])),
            Ok(1)
        );
        assert!(sub.is_dir(), "an empty directory was removed without -r");
    }

    /// `rm -rf` on a symlink-to-directory removes the LINK.
    ///
    /// `/sysroot/var/run` is exactly that symlink, and following it would empty
    /// the real /run — with the boot continuing as though it had tidied up.
    #[test]
    fn rm_r_removes_a_symlink_without_following_it() {
        let admission = Alloc::UNLIMITED;
        let d = scratch("rm");
        let real = d.join("real");
        std::fs::create_dir_all(&real).unwrap();
        std::fs::write(real.join("keep"), b"x").unwrap();
        let link = d.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert_eq!(
            rm(&admission, &args(&["-rf", &link.to_string_lossy()])),
            Ok(0)
        );
        assert!(!link.exists(), "the link survived");
        assert!(
            real.join("keep").exists(),
            "rm followed the symlink and emptied the directory it pointed at"
        );
    }

    /// The forge's every-boot cleanup of its retired public origin
    /// (`RETIRED_FORGE_STATE` in the system recipe): absent operands, a
    /// symlinked operand and a tree holding links to elsewhere. Nothing
    /// outside the named paths goes, and the status stays zero.
    #[test]
    fn rm_rf_removes_retired_state_without_following_its_links() {
        let admission = Alloc::UNLIMITED;
        let root = td_fs::TempDir::new("rm-retired").unwrap();
        let kept = root.join("kept");
        std::fs::create_dir_all(kept.join("dir")).unwrap();
        std::fs::write(kept.join("dir/key"), b"x").unwrap();
        std::fs::write(kept.join("file"), b"x").unwrap();
        let var = root.join("var");
        let home = var.join("home/td-https");
        std::fs::create_dir_all(home.join("nested")).unwrap();
        std::fs::write(home.join("account"), b"key").unwrap();
        std::os::unix::fs::symlink(kept.join("dir"), home.join("nested/dir")).unwrap();
        std::os::unix::fs::symlink(kept.join("file"), home.join("file")).unwrap();
        std::fs::create_dir_all(var.join("lib/td")).unwrap();
        std::os::unix::fs::symlink(kept.join("dir"), var.join("lib/td/forge-public")).unwrap();
        std::fs::create_dir_all(var.join("log/svc")).unwrap();
        std::fs::write(var.join("log/svc/public-https.log"), b"log").unwrap();
        let operands = [
            "lib/td/forge-public",
            "lib/td/forge-snapshots",
            "home/td-https",
            "log/svc/public-https.log",
            "log/svc/public-https.log.1",
        ]
        .map(|path| var.join(path).to_string_lossy().into_owned());
        let mut argv = vec!["-rf"];
        argv.extend(operands.iter().map(String::as_str));
        assert_eq!(rm(&admission, &args(&argv)), Ok(0));
        for operand in &operands {
            assert!(std::fs::symlink_metadata(operand).is_err(), "{operand}");
        }
        assert!(kept.join("dir/key").exists() && kept.join("file").exists());
        // The next boot finds nothing and stays quiet.
        assert_eq!(rm(&admission, &args(&argv)), Ok(0));
    }

    #[test]
    fn recursive_target_checks_reject_root_and_dot_names_without_removing_anything() {
        for name in ["/", "///", ".", "..", "dir/..", "dir/../", "dir/."] {
            assert_eq!(
                removal_target(Path::new(name), true).unwrap_err().kind(),
                ErrorKind::InvalidInput,
                "{name}"
            );
        }
        let dir = scratch("rm-root-alias");
        std::os::unix::fs::symlink("/", dir.join("root")).unwrap();
        let alias = dir.join("root/");
        assert_eq!(
            removal_target(&alias, true).unwrap_err().kind(),
            ErrorKind::PermissionDenied
        );
        assert!(removal_target(&dir.join("root"), true)
            .unwrap()
            .is_symlink());
    }

    /// `-f` swallows a missing operand; without it, that is status 1.
    #[test]
    fn rm_f_is_silent_about_what_is_not_there() {
        let admission = Alloc::UNLIMITED;
        let missing = format!("/nonexistent/td-util-{}", std::process::id());
        assert_eq!(rm(&admission, &args(&["-f", &missing])), Ok(0));
        assert_eq!(rm(&admission, &args(&[&missing])), Ok(1));
        assert!(
            rm(&admission, &args(&[])).is_err(),
            "no operand and no -f is a usage error"
        );
        assert_eq!(rm(&admission, &args(&["-f"])), Ok(0));
    }
    /// A directory needs -r; without it this must not silently recurse.
    #[test]
    fn rm_refuses_a_directory_without_r() {
        let admission = Alloc::UNLIMITED;
        let d = scratch("rmdir");
        let sub = d.join("sub");
        std::fs::create_dir_all(sub.join("inner")).unwrap();
        assert_eq!(
            rm(&admission, &args(&["-f", &sub.to_string_lossy()])),
            Ok(1),
            "-f alone must not recurse"
        );
        assert!(sub.is_dir(), "the directory was removed without -r");
        assert_eq!(
            rm(&admission, &args(&["-rf", &sub.to_string_lossy()])),
            Ok(0)
        );
        assert!(!sub.exists());
    }
    #[test]
    fn install_reserves_before_creating_directories_or_replacing_files() {
        for (flags, existing) in [
            (&["-d", "-m700"][..], false),
            (&["-D"][..], false),
            (&["-m755"][..], true),
        ] {
            let d = scratch("install-budget");
            let source = d.join("src");
            let target = d.join("parent/out");
            fs::write(&source, b"new").unwrap();
            if existing {
                fs::create_dir(d.join("parent")).unwrap();
                fs::write(&target, b"old").unwrap();
            }
            let mut argv = args(flags);
            if !flags.contains(&"-d") {
                argv.push(source.into_os_string());
            }
            argv.push(target.clone().into_os_string());
            let mut limit = 0;
            loop {
                let result = install(&Alloc::new(limit), &argv);
                if result == Ok(0) {
                    break;
                }
                assert_eq!(result, Ok(1));
                if existing {
                    assert_eq!(fs::read(&target).unwrap(), b"old");
                    assert_eq!(fs::read_dir(d.join("parent")).unwrap().count(), 1);
                } else {
                    assert!(!d.join("parent").exists());
                }
                limit += 1;
                assert!(limit <= 12);
            }
            assert!(limit > 0);
            let unlimited = Alloc::UNLIMITED;
            assert_eq!(install(&unlimited, &argv), Ok(0));
            if flags.contains(&"-d") {
                assert!(target.is_dir());
            } else {
                assert_eq!(fs::read(target).unwrap(), b"new");
            }
        }
    }

    fn ino(path: &Path) -> u64 {
        use std::os::unix::fs::MetadataExt;
        std::fs::symlink_metadata(path).unwrap().ino()
    }

    #[test]
    fn mv_unwinds_partial_copies_at_every_reservation() {
        let d = scratch("mv-cross-budget");
        let src = d.join("source");
        let dst = d.join("dest");
        fs::create_dir(&src).unwrap();
        fs::write(src.join("tool"), b"tool").unwrap();
        std::os::unix::fs::symlink("tool", src.join("link")).unwrap();
        let unlimited = Alloc::UNLIMITED;
        assert!(crate::moves::across(&unlimited, &src, &d.join("absent/out")).is_err());
        assert!(crate::moves::across(&unlimited, &src, &src.join("nested")).is_err());
        assert_eq!(fs::read_dir(&src).unwrap().count(), 2);
        let mut limit = 0;
        while let Err(e) = crate::moves::across(&Alloc::new(limit), &src, &dst) {
            assert_eq!(e.kind(), ErrorKind::OutOfMemory, "{e:?}");
            assert_eq!(fs::read_dir(&d).unwrap().count(), 1);
            assert_eq!(fs::read(src.join("link")).unwrap(), b"tool");
            assert!(!dst.exists());
            limit += 1;
            assert!(limit <= 128);
        }
        assert!(limit > 0);
        assert!(!src.exists());
        assert_eq!(fs::read(dst.join("link")).unwrap(), b"tool");
        assert_eq!(fs::read_dir(&d).unwrap().count(), 1);
        crate::moves::across(&unlimited, &dst, &src).unwrap();
        assert!(src.join("link").is_symlink());
    }

    #[test]
    fn mv_reserves_destinations_before_renaming_any_source() {
        let d = scratch("mv-budget");
        let paths = ["first", "second", "into"].map(|s| d.join(s).into_os_string());
        fs::create_dir(d.join("into")).unwrap();
        for name in ["first", "second"] {
            fs::write(d.join(name), b"ok").unwrap();
        }
        let mut limit = 0;
        loop {
            let status = mv(&Alloc::new(limit), &paths);
            if status == Ok(0) {
                break;
            }
            assert_eq!(status, Ok(1));
            assert!(d.join("first").is_file() && d.join("second").is_file());
            assert!(fs::read_dir(d.join("into")).unwrap().next().is_none());
            limit += 1;
            assert!(limit <= 16);
        }
        assert!(limit > 0);
        let again = [
            d.join("into/first").into_os_string(),
            d.join("back").into_os_string(),
        ];
        let unlimited = Alloc::UNLIMITED;
        assert_eq!(mv(&unlimited, &again), Ok(0));
        assert!(d.join("back").is_file());
    }

    /// `mv` renames (the inode survives, so nothing was copied), moves into an
    /// existing directory, and refuses what it does not implement rather than
    /// guessing.
    #[test]
    fn mv_renames_or_moves_into_a_directory() {
        let admission = Alloc::UNLIMITED;
        let d = scratch("mv");
        let a = d.join("a");
        let b = d.join("b");
        let into = d.join("into");
        std::fs::create_dir_all(a.join("inner")).unwrap();
        std::fs::create_dir_all(&into).unwrap();
        let before = ino(&a);
        let s = |p: &Path| p.to_string_lossy().into_owned();
        assert_eq!(mv(&admission, &args(&[&s(&a), &s(&b)])), Ok(0));
        assert!(
            !a.exists() && b.join("inner").is_dir(),
            "rename did not happen"
        );
        assert_eq!(ino(&b), before, "the rename copied");
        assert_eq!(mv(&admission, &args(&[&s(&b), &s(&into)])), Ok(0));
        let moved = into.join("b");
        assert!(
            !b.exists() && moved.join("inner").is_dir(),
            "did not move into"
        );
        assert_eq!(ino(&moved), before, "the move into a directory copied");
        assert!(
            mv(&admission, &args(&[&s(&b), &s(&a)])) == Ok(1),
            "a missing source must fail"
        );
        let (s1, s2) = (d.join("s1"), d.join("s2"));
        std::fs::create_dir_all(&s1).unwrap();
        std::fs::create_dir_all(&s2).unwrap();
        for argv in [
            vec!["--unsupported".to_string(), s(&moved), s(&a)],
            vec![s(&moved)],
            vec![s(&s1), s(&s2), s(&a)],
        ] {
            let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
            assert!(
                mv(&admission, &args(&argv)) == Ok(1),
                "{argv:?} must be refused"
            );
        }
        assert!(
            moved.is_dir() && !a.exists(),
            "a refused mv moved something"
        );
        assert!(s1.is_dir() && s2.is_dir() && !into.join("s1").exists());
    }

    #[test]
    fn cp_reserves_all_destination_names_before_overwriting() {
        let d = scratch("cp-reserve");
        let out = d.join("out");
        fs::create_dir(&out).unwrap();
        for name in ["first", "second"] {
            fs::write(d.join(name), b"new").unwrap();
            fs::write(out.join(name), b"old").unwrap();
        }
        let args = [
            d.join("first").into_os_string(),
            d.join("second").into_os_string(),
            out.as_os_str().into(),
        ];
        let mut limit = 0;
        loop {
            let result = cp(&Alloc::new(limit), &args);
            if result == Ok(0) {
                break;
            }
            assert_eq!(result, Ok(1));
            for name in ["first", "second"] {
                assert_eq!(fs::read(d.join(name)).unwrap(), b"new");
                assert_eq!(fs::read(out.join(name)).unwrap(), b"old");
            }
            limit += 1;
            assert!(limit <= 32);
        }
        assert!(limit > 0);
        for name in ["first", "second"] {
            assert_eq!(fs::read(out.join(name)).unwrap(), b"new");
        }
        assert_eq!(cp(&Alloc::new(0), &["--unknown".into()]), Ok(1));
    }

    #[test]
    fn cp_refuses_protected_clones_before_reserving_a_staging_name() {
        let d = scratch("cp-preflight");
        let src = d.join("src");
        let dst = d.join("dst");
        fs::write(&src, b"new").unwrap();
        fs::write(&dst, b"old").unwrap();
        symlink("dst", d.join("link")).unwrap();
        fs::hard_link(&dst, d.join("hard")).unwrap();
        let _socket = std::os::unix::net::UnixListener::bind(d.join("socket")).unwrap();
        let metadata = fs::metadata(&src).unwrap();
        let unlimited = Alloc::UNLIMITED;
        let argv = args(&["--reflink=always"]);
        let opt = options(&unlimited, &argv, COPY_FLAGS, 0).unwrap();
        for path in ["link", "hard", "socket"] {
            let err =
                copy_entry(&Alloc::new(0), &src, &d.join(path), &metadata, &opt, 0).unwrap_err();
            assert_eq!(err.kind(), ErrorKind::InvalidInput, "{path}");
        }
    }

    #[test]
    fn cp_force_refusal_preserves_the_link_and_its_referent() {
        let d = scratch("cp-force-oom");
        let src = d.join("src");
        let dst = d.join("dst");
        fs::write(&src, b"new").unwrap();
        fs::write(d.join("keep"), b"old").unwrap();
        symlink("keep", &dst).unwrap();
        let args = ["-f".into(), src.as_os_str().into(), dst.as_os_str().into()];
        let mut limit = 0;
        loop {
            let result = cp(&Alloc::new(limit), &args);
            assert_eq!(fs::read(&src).unwrap(), b"new");
            assert_eq!(fs::read(d.join("keep")).unwrap(), b"old");
            assert_eq!(fs::read_dir(&d).unwrap().count(), 3);
            if result == Ok(0) {
                break;
            }
            assert_eq!(result, Ok(1));
            assert_eq!(fs::read_link(&dst).unwrap(), Path::new("keep"));
            limit += 1;
            assert!(limit <= 16);
        }
        assert!(limit > 0);
        assert!(!dst.is_symlink());
        assert_eq!(fs::read(&dst).unwrap(), b"new");
    }

    #[test]
    fn cp_recursive_refusal_keeps_the_original_and_cleans_up_staging() {
        let d = scratch("cp-tree");
        let src = d.join("src");
        let out = d.join("out");
        fs::create_dir(&src).unwrap();
        fs::create_dir(&out).unwrap();
        fs::write(src.join("file"), b"new").unwrap();
        fs::write(out.join("file"), b"old").unwrap();
        let args = [
            "-R".into(),
            "-P".into(),
            "--remove-destination".into(),
            "--".into(),
            src.join(".").into_os_string(),
            out.as_os_str().into(),
        ];
        let mut limit = 0;
        loop {
            let result = cp(&Alloc::new(limit), &args);
            if result == Ok(0) {
                break;
            }
            assert_eq!(result, Ok(1));
            assert_eq!(fs::read(src.join("file")).unwrap(), b"new");
            assert_eq!(fs::read(out.join("file")).unwrap(), b"old");
            assert_eq!(fs::read_dir(&out).unwrap().count(), 1);
            limit += 1;
            assert!(limit <= 32);
        }
        assert!(limit > 0);
        assert_eq!(fs::read(out.join("file")).unwrap(), b"new");
        let unlimited = Alloc::UNLIMITED;
        assert_eq!(cp(&unlimited, &args), Ok(0));
    }

    #[test]
    fn failed_cross_device_copy_leaves_the_source_and_destination_alone() {
        let d = scratch("mv-xdev");
        let src = d.join("from");
        let dst = d.join("to");
        fs::create_dir(&src).unwrap();
        fs::write(src.join("keep"), b"x").unwrap();
        let _socket = std::os::unix::net::UnixListener::bind(src.join("socket")).unwrap();
        let unlimited = Alloc::UNLIMITED;
        let r = crate::moves::across(&unlimited, &src, &dst);
        let left = (src.exists(), dst.exists());
        assert!(r.is_err());
        assert_eq!(fs::read(src.join("keep")).unwrap(), b"x");
        assert_eq!(fs::read_dir(&d).unwrap().count(), 1);
        assert_eq!(left, (true, false), "a refused cross-device mv moved data");
    }

    #[test]
    fn ln_reservation_refusal_preserves_the_destination() {
        let d = scratch("ln-reserve");
        let source = d.join("source");
        let dir = d.join("dir");
        let dest = dir.join("source");
        fs::create_dir(&dir).unwrap();
        fs::write(&source, b"new").unwrap();
        fs::write(&dest, b"old").unwrap();
        let args = ["-f".into(), source.into_os_string(), dir.as_os_str().into()];
        let mut limit = 0;
        loop {
            let result = ln(&Alloc::new(limit), &args);
            if result == Ok(0) {
                break;
            }
            assert_eq!(result, Ok(1));
            assert_eq!(fs::read(&dest).unwrap(), b"old");
            assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
            limit += 1;
            assert!(limit <= 16);
        }
        assert!(limit > 0);
        assert_eq!(fs::read(&dest).unwrap(), b"new");
        fs::remove_file(&dest).unwrap();
        let unlimited = Alloc::UNLIMITED;
        assert_eq!(ln(&unlimited, &args), Ok(0));
        assert_eq!(fs::read(&dest).unwrap(), b"new");
    }

    #[test]
    fn symbolic_target_check_is_fallible_before_replacement() {
        let d = scratch("ln-symbolic");
        let dest = d.join("dest");
        fs::write(&dest, b"old").unwrap();
        let args = ["-sf".into(), "missing".into(), dest.as_os_str().into()];
        let mut limit = 0;
        loop {
            let code = ln(&Alloc::new(limit), &args);
            if code == Ok(0) {
                break;
            }
            assert_eq!(code, Ok(1));
            assert_eq!(fs::read(&dest).unwrap(), b"old");
            assert_eq!(fs::read_dir(&d).unwrap().count(), 1);
            limit += 1;
            assert!(limit <= 16);
        }
        assert!(limit > 0);
        assert_eq!(fs::read_link(&dest).unwrap(), Path::new("missing"));
    }

    #[test]
    fn repeated_temporary_name_collisions_leave_the_destination_alone() {
        let d = scratch("ln-collisions");
        let dest = d.join("dest");
        fs::write(&dest, b"keep").unwrap();
        let mut attempts = 0;
        let unlimited = Alloc::UNLIMITED;
        let result = temporary(&unlimited, &dest, |_| {
            attempts += 1;
            assert!(attempts <= 1024);
            Err(ErrorKind::AlreadyExists.into())
        });
        assert_eq!(result.unwrap_err().kind(), ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&dest).unwrap(), b"keep");
    }

    /// A hard link to a directory is refused.
    #[test]
    fn ln_can_make_a_symbolic_link_to_a_directory() {
        let admission = Alloc::UNLIMITED;
        let d = scratch("ln");
        let dir = d.join("directory");
        fs::create_dir(&dir).unwrap();
        let link = d.join("l");
        let source = dir.into_os_string();
        assert_eq!(
            ln(
                &admission,
                &["-s".into(), source.clone(), link.as_os_str().into()]
            ),
            Ok(0)
        );
        assert_eq!(std::fs::read_link(&link).unwrap(), Path::new(&source));
        assert_eq!(
            ln(&admission, &[source.clone(), d.join("h").into_os_string()]),
            Ok(1),
            "ln without -s must refuse to hard-link a directory"
        );
        assert_eq!(
            ln(&admission, &["-s".into(), source]),
            Ok(1),
            "one operand is a usage error"
        );
    }
}
