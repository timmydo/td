//! Directory and file information, with byte-preserving path output.
use crate::allocation::{self, Alloc};
use crate::fileops::{child, options, Options, Status};
use std::ffi::OsString;
use std::fs::{self, Metadata};
use std::io::{self, ErrorKind, IsTerminal, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};

fn mode(meta: &Metadata) -> [u8; 10] {
    let t = meta.file_type();
    let kind = if t.is_dir() {
        b'd'
    } else if t.is_symlink() {
        b'l'
    } else if t.is_fifo() {
        b'p'
    } else if t.is_socket() {
        b's'
    } else if t.is_char_device() {
        b'c'
    } else if t.is_block_device() {
        b'b'
    } else {
        b'-'
    };
    let mut result = [b'-'; 10];
    let [first, tail @ ..] = &mut result;
    *first = kind;
    for (position, (&mark, slot)) in b"rwxrwxrwx".iter().zip(tail).enumerate() {
        let present = meta.mode() & (0o400 >> position) != 0;
        *slot = match position {
            2 if meta.mode() & 0o4000 != 0 => {
                if present {
                    b's'
                } else {
                    b'S'
                }
            }
            5 if meta.mode() & 0o2000 != 0 => {
                if present {
                    b's'
                } else {
                    b'S'
                }
            }
            8 if meta.mode() & 0o1000 != 0 => {
                if present {
                    b't'
                } else {
                    b'T'
                }
            }
            _ if present => mark,
            _ => b'-',
        };
    }
    result
}

// Data from a directory or account file must not become terminal commands.
// Preserve printable UTF-8, and quote literal backslashes unambiguously.
fn field(w: &mut impl Write, bytes: &[u8], terminal: bool) -> io::Result<()> {
    if !terminal {
        return w.write_all(bytes);
    }
    for chunk in bytes.utf8_chunks() {
        let text = chunk.valid();
        let mut start = 0;
        for (pos, ch) in text.char_indices() {
            if ch.is_control() || ch == '\\' {
                w.write_all(text.as_bytes().get(start..pos).unwrap_or_default())?;
                start = pos + ch.len_utf8();
                if ch == '\\' {
                    w.write_all(b"\\\\")?;
                } else {
                    for b in text.as_bytes().get(pos..start).unwrap_or_default() {
                        write!(w, "\\x{b:02x}")?;
                    }
                }
            }
        }
        w.write_all(text.as_bytes().get(start..).unwrap_or_default())?;
        for b in chunk.invalid() {
            write!(w, "\\x{b:02x}")?;
        }
    }
    Ok(())
}

struct View {
    zone: td_civil::Zone,
    terminal: bool,
}

#[derive(Default)]
struct Owner {
    terminal: bool,
    id: Option<u32>,
    name: Option<Vec<u8>>,
}

impl Owner {
    fn lookup(&mut self, a: &Alloc, user: bool, id: u32, numeric: bool) -> io::Result<()> {
        if self.id != Some(id) {
            self.name = if numeric {
                None
            } else {
                match crate::accounts::lookup(a, user, id) {
                    Ok(name) => name,
                    // Build roots do not always provide readable account files.
                    Err(e)
                        if matches!(
                            e.kind(),
                            ErrorKind::NotFound | ErrorKind::PermissionDenied
                        ) =>
                    {
                        None
                    }
                    Err(e) => return Err(e),
                }
            };
            self.id = Some(id);
        }
        Ok(())
    }

    fn write(&self, w: &mut impl Write, id: u32) -> io::Result<()> {
        match &self.name {
            Some(name) => field(w, name, self.terminal),
            None => write!(w, "{id}"),
        }
    }
}

fn size(w: &mut impl Write, n: u64, human: bool) -> io::Result<()> {
    if !human || n < 1024 {
        return write!(w, "{n}");
    }
    let mut divisor = 1024u128;
    for unit in ['K', 'M', 'G', 'T', 'P', 'E'] {
        let tenths = (u128::from(n) * 10).div_ceil(divisor);
        if tenths < 100 {
            return write!(w, "{}.{}{unit}", tenths / 10, tenths % 10);
        }
        let whole = tenths.div_ceil(10);
        if whole < 1024 {
            return write!(w, "{whole}{unit}");
        }
        divisor *= 1024;
    }
    write!(w, "{n}")
}

fn time(w: &mut impl Write, stamp: i64) -> io::Result<()> {
    let c = td_civil::unix_to_civil_utc(stamp);
    if c.year < 0 {
        w.write_all(b"-")?;
    }
    write!(
        w,
        "{:04}-{:02}-{:02} {:02}:{:02}",
        c.year.unsigned_abs(),
        c.month,
        c.day,
        c.hour,
        c.minute
    )
}

use std::borrow::Cow;
use std::ffi::OsStr;

struct Entry<'a> {
    name: Cow<'a, OsStr>,
    meta: Option<Metadata>,
    link: Option<PathBuf>,
}

impl Entry<'_> {
    fn directory(&self, opt: &Options<'_>) -> bool {
        !opt.has(b'd') && self.meta.as_ref().is_some_and(Metadata::is_dir)
    }
}

fn long(opt: &Options<'_>) -> bool {
    opt.has(b'l') || opt.has(b'n')
}

fn inspect<'a>(
    opt: &Options<'_>,
    name: Cow<'a, OsStr>,
    path: &Path,
    operand: bool,
) -> io::Result<Entry<'a>> {
    // Plain listings need only read permission on the directory.
    if !operand && !long(opt) && !b"FiLSt".iter().any(|&flag| opt.has(flag)) {
        return Ok(Entry {
            name,
            meta: None,
            link: None,
        });
    }
    let meta = if opt.has(b'L') {
        path.metadata()?
    } else {
        let m = path.symlink_metadata()?;
        if operand && m.is_symlink() && !opt.has(b'd') && !opt.has(b'F') && !long(opt) {
            path.metadata().ok().filter(Metadata::is_dir).unwrap_or(m)
        } else {
            m
        }
    };
    let link = if long(opt) && meta.is_symlink() {
        Some(fs::read_link(path)?)
    } else {
        None
    };
    Ok(Entry {
        name,
        meta: Some(meta),
        link,
    })
}

fn report(status: &mut u8, path: &Path, e: io::Error) -> io::Result<()> {
    if e.kind() == ErrorKind::OutOfMemory {
        return Err(e);
    }
    let mut err = io::stderr().lock();
    let terminal = err.is_terminal();
    let _ = err.write_all(b"ls: ");
    let _ = field(&mut err, path.as_os_str().as_bytes(), terminal);
    let _ = writeln!(err, ": {e}");
    *status = 2;
    Ok(())
}

fn sort(opt: &Options<'_>, entries: &mut [Entry<'_>]) {
    entries.sort_unstable_by(|x, y| {
        let order = match (&x.meta, &y.meta) {
            (Some(x), Some(y)) if opt.has(b't') => {
                (y.mtime(), y.mtime_nsec()).cmp(&(x.mtime(), x.mtime_nsec()))
            }
            (Some(x), Some(y)) if opt.has(b'S') => y.len().cmp(&x.len()),
            _ => std::cmp::Ordering::Equal,
        };
        order.then_with(|| x.name.cmp(&y.name))
    });
    if opt.has(b'r') {
        entries.reverse();
    }
}

fn listing(
    a: &Alloc,
    w: &mut impl Write,
    opt: &Options<'_>,
    entries: &[Entry<'_>],
    view: &View,
) -> io::Result<()> {
    let owner = || Owner {
        terminal: view.terminal,
        ..Owner::default()
    };
    let mut user = owner();
    let mut group = owner();
    for entry in entries {
        let name = entry.name.as_bytes();
        let Some(m) = &entry.meta else {
            field(w, name, view.terminal)?;
            w.write_all(b"\n")?;
            continue;
        };
        if long(opt) {
            user.lookup(a, true, m.uid(), opt.has(b'n'))?;
            group.lookup(a, false, m.gid(), opt.has(b'n'))?;
        }
        if opt.has(b'i') {
            write!(w, "{} ", m.ino())?;
        }
        if long(opt) {
            w.write_all(&mode(m))?;
            write!(w, " {} ", m.nlink())?;
            user.write(w, m.uid())?;
            w.write_all(b" ")?;
            group.write(w, m.gid())?;
            w.write_all(b" ")?;
            size(w, m.len(), opt.has(b'h'))?;
            w.write_all(b" ")?;
            let offset = view.zone.offset_at(m.mtime());
            time(w, m.mtime().saturating_add(i64::from(offset)))?;
            w.write_all(b" ")?;
        }
        field(w, name, view.terminal)?;
        if opt.has(b'F') {
            if m.is_dir() {
                w.write_all(b"/")?;
            } else if m.is_symlink() {
                w.write_all(b"@")?;
            } else if m.file_type().is_fifo() {
                w.write_all(b"|")?;
            } else if m.file_type().is_socket() {
                w.write_all(b"=")?;
            } else if m.is_file() && m.mode() & 0o111 != 0 {
                w.write_all(b"*")?;
            }
        }

        if let Some(link) = &entry.link {
            w.write_all(b" -> ")?;
            field(w, link.as_os_str().as_bytes(), view.terminal)?;
        }
        w.write_all(b"\n")?;
    }
    Ok(())
}

fn list_dir(
    a: &Alloc,
    opt: &Options<'_>,
    w: &mut impl Write,
    dir: &Path,
    status: &mut u8,
    prior: &mut bool,
    view: &View,
) -> io::Result<()> {
    let read = match fs::read_dir(dir) {
        Ok(read) => read,
        Err(e) => return report(status, dir, e),
    };
    let mut entries = Vec::new();
    let mut add = |name: Cow<'static, OsStr>, status: &mut u8| -> io::Result<()> {
        let path = child(a, dir, &name)?;
        match inspect(opt, name, &path, false) {
            Ok(entry) => allocation::push_in(a, &mut entries, entry)
                .map_err(|_| ErrorKind::OutOfMemory.into()),
            Err(e) => report(status, &path, e),
        }
    };
    if opt.has(b'a') {
        add(Cow::Borrowed(OsStr::new(".")), status)?;
        add(Cow::Borrowed(OsStr::new("..")), status)?;
    }
    for result in read {
        let name = match result {
            Ok(entry) => entry.file_name(),
            Err(e) => {
                report(status, dir, e)?;
                continue;
            }
        };
        if name.as_bytes().starts_with(b".") && !opt.has(b'a') && !opt.has(b'A') {
            continue;
        }
        add(Cow::Owned(name), status)?;
    }
    sort(opt, &mut entries);
    if opt.paths.len() > 1 {
        if *prior {
            writeln!(w)?;
        }
        field(w, dir.as_os_str().as_bytes(), view.terminal)?;
        writeln!(w, ":")?;
        *prior = true;
    }
    if long(opt) {
        let blocks = entries
            .iter()
            .filter_map(|e| e.meta.as_ref())
            .fold(0u64, |v, m| v.saturating_add(m.blocks()));
        writeln!(w, "total {}", blocks.div_ceil(2))?;
    }
    listing(a, w, opt, &entries, view)
}

fn show(a: &Alloc, opt: &Options<'_>, out: &mut impl Write) -> io::Result<u8> {
    let mut status = 0;
    let mut files = Vec::new();
    let mut dirs = Vec::new();
    for &p in &opt.paths {
        match inspect(opt, Cow::Borrowed(p.as_os_str()), p, true) {
            Ok(entry) => {
                let entries = if entry.directory(opt) {
                    &mut dirs
                } else {
                    &mut files
                };
                allocation::push_in(a, entries, entry).map_err(|_| ErrorKind::OutOfMemory)?;
            }
            Err(e) => report(&mut status, p, e)?,
        }
    }
    sort(opt, &mut files);
    sort(opt, &mut dirs);
    let zone = if long(opt) {
        let mut scratch = allocation::filled_vec(a, td_civil::tzif::MAX_BYTES, 0)
            .map_err(|_| ErrorKind::OutOfMemory)?;
        td_civil_std::local_zone(&mut scratch)
    } else {
        td_civil::Zone::utc()
    };
    let view = View {
        zone,
        terminal: io::stdout().is_terminal(),
    };
    listing(a, out, opt, &files, &view)?;
    let mut prior = !files.is_empty();
    for entry in dirs {
        list_dir(
            a,
            opt,
            out,
            Path::new(&entry.name),
            &mut status,
            &mut prior,
            &view,
        )?;
    }
    out.flush()?;
    Ok(status)
}

fn execute(a: &Alloc, args: &[OsString], out: &mut impl Write) -> Status {
    let mut opt = match options(a, args, "1aAdFilLhnrtS", 0) {
        Ok(opt) => opt,
        Err(message) => {
            if !message.is_empty() {
                let mut err = io::stderr().lock();
                let terminal = err.is_terminal();
                let _ = err.write_all(b"ls: ");
                let _ = field(&mut err, message.as_bytes(), terminal);
                let _ = writeln!(err);
            }
            return Ok(2);
        }
    };
    if opt.paths.is_empty() && allocation::push_in(a, &mut opt.paths, Path::new(".")).is_err() {
        crate::emit_err("ls: out of memory\n");
        return Ok(2);
    }
    let status = match show(a, &opt, out) {
        Ok(status) => status,
        Err(e) if e.kind() == ErrorKind::BrokenPipe => 0,
        Err(e) if e.kind() == ErrorKind::OutOfMemory => {
            crate::emit_err("ls: out of memory\n");
            2
        }
        Err(e) => {
            let _ = writeln!(io::stderr().lock(), "ls: {e}");
            2
        }
    };
    Ok(status)
}

#[cfg(test)]
#[test]
fn write_failure_after_the_last_reservation_still_reports_status_two() {
    #[derive(Default)]
    struct Full(bool);
    impl Write for Full {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            self.0 = true;
            Err(ErrorKind::StorageFull.into())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let args = ["-d".into(), ".".into()];
    let mut limit = 0;
    let mut full = Full::default();
    while !full.0 {
        assert_eq!(execute(&Alloc::new(limit), &args, &mut full), Ok(2));
        limit += 1;
        assert!(limit < 16);
    }
}

#[cfg(test)]
#[test]
fn negative_years_keep_all_four_digits() -> io::Result<()> {
    let stamp = td_civil::civil_to_unix_utc(&td_civil::Civil::new(-1, 1, 2, 3, 4, 5))
        .ok_or(ErrorKind::InvalidData)?;
    let mut out = Vec::new();
    time(&mut out, stamp)?;
    assert_eq!(out, b"-0001-01-02 03:04");
    Ok(())
}

#[cfg(test)]
#[test]
fn a_closed_pipe_on_flush_is_success() {
    struct ClosedOnFlush;
    impl Write for ClosedOnFlush {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Err(ErrorKind::BrokenPipe.into())
        }
    }

    let admission = Alloc::UNLIMITED;
    assert_eq!(
        execute(&admission, &["-d".into(), ".".into()], &mut ClosedOnFlush),
        Ok(0)
    );
}

#[cfg(test)]
#[test]
fn listed_rows_are_complete_on_reservation_refusal() -> io::Result<()> {
    let d = td_fs::TempDir::new("ls-limit")?;
    let admission = Alloc::UNLIMITED;
    fs::write(child(&admission, d.path(), OsStr::new("file"))?, b"new")?;
    let args = ["-la".into(), d.path().as_os_str().into()];
    let mut expected = Vec::new();
    assert_eq!(execute(&admission, &args, &mut expected), Ok(0));
    let mut limit = 0;
    loop {
        let mut actual = Vec::new();
        let result = execute(&Alloc::new(limit), &args, &mut actual);
        if result == Ok(0) {
            assert_eq!(actual, expected);
            break;
        }
        assert_eq!(result, Ok(2));
        assert!(actual.is_empty() || actual.ends_with(b"\n"));
        assert!(expected.starts_with(&actual));
        limit += 1;
        assert!(limit < 512);
    }
    assert!(limit > 0);
    Ok(())
}

pub fn ls(a: &Alloc, args: &[OsString]) -> Status {
    if let Some(info) = crate::text::info(args, "ls", "[-1aAdFilLhnrtS] [FILE...]") {
        return info;
    }
    let status = execute(a, args, &mut io::stdout().lock())?;
    Ok(status)
}

fn du_error(status: &mut u8, path: &Path, e: io::Error) -> io::Result<()> {
    if e.kind() == ErrorKind::OutOfMemory {
        return Err(e);
    }
    let _ = writeln!(io::stderr().lock(), "du: {}: {e}", path.display());
    *status = 1;
    Ok(())
}

fn disk_usage(
    a: &Alloc,
    w: &mut impl Write,
    opt: &Options<'_>,
    max_depth: usize,
) -> io::Result<u8> {
    enum Job {
        Visit(PathBuf, usize),
        Finish(PathBuf, usize, u64),
    }
    let mut seen = std::collections::HashMap::new();
    let mut total = 0u64;
    let mut status = 0;
    let mut jobs = Vec::new();
    let push =
        |v: &mut Vec<Job>, job| allocation::push_in(a, v, job).map_err(|_| ErrorKind::OutOfMemory);
    for root in &opt.paths {
        let mut device = None;
        push(
            &mut jobs,
            Job::Visit(child(a, Path::new(""), root.as_os_str())?, 0),
        )?;
        while let Some(job) = jobs.pop() {
            let (path, depth, count) = match job {
                Job::Visit(path, depth) => {
                    let meta = match path.symlink_metadata() {
                        Ok(meta) => meta,
                        Err(e) => {
                            du_error(&mut status, &path, e)?;
                            continue;
                        }
                    };
                    if opt.has(b'x') && *device.get_or_insert(meta.dev()) != meta.dev() {
                        continue;
                    }
                    // Include directories and single-link files for overlapping roots
                    // and for trees reachable again through a bind mount.
                    let pair = (meta.dev(), meta.ino());
                    if seen.contains_key(&pair) {
                        continue;
                    }
                    crate::hash_map::insert(a, &mut seen, pair, ())
                        .map_err(|_| ErrorKind::OutOfMemory)?;
                    let before = total;
                    let bytes = if opt.has(b'b') {
                        meta.len()
                    } else {
                        meta.blocks().saturating_mul(512)
                    };
                    total = total.checked_add(bytes).ok_or(ErrorKind::InvalidData)?;
                    if meta.is_dir() {
                        let start = jobs.len();
                        match fs::read_dir(&path) {
                            Ok(entries) => {
                                for entry in entries {
                                    match entry {
                                        Ok(entry) => {
                                            let next = child(a, &path, &entry.file_name())?;
                                            push(&mut jobs, Job::Visit(next, depth + 1))?;
                                        }
                                        Err(e) => du_error(&mut status, &path, e)?,
                                    }
                                }
                            }
                            Err(e) => du_error(&mut status, &path, e)?,
                        }
                        // Put the rollup below its children without copying the parent path.
                        push(&mut jobs, Job::Finish(path, depth, before))?;
                        jobs.get_mut(start..)
                            .ok_or(ErrorKind::InvalidData)?
                            .rotate_right(1);
                        continue;
                    }
                    if depth != 0 && !opt.has(b'a') {
                        continue;
                    }
                    (path, depth, bytes)
                }
                Job::Finish(path, depth, before) => (path, depth, total.saturating_sub(before)),
            };
            if depth <= max_depth {
                usage_line(w, opt, count, path.as_os_str().as_bytes())?;
            }
        }
    }
    if opt.has(b'c') {
        usage_line(w, opt, total, b"total")?;
    }
    Ok(status)
}

fn usage_line(w: &mut impl Write, opt: &Options<'_>, bytes: u64, name: &[u8]) -> io::Result<()> {
    let divider = if opt.has(b'h') {
        1
    } else if opt.has(b'm') {
        1 << 20
    } else if opt.has(b'b') && !opt.has(b'k') {
        1
    } else {
        1024
    };
    size(w, bytes.div_ceil(divider), opt.has(b'h'))?;
    w.write_all(b"\t")?;
    w.write_all(name)?;
    writeln!(w)
}

pub fn du(a: &Alloc, args: &[OsString]) -> Status {
    if let Some(info) = crate::text::info(args, "du", "[-abchkmsx] [-d DEPTH] [FILE...]") {
        return info;
    }
    let mut opt = match options(a, args, "abcdhkmsx", b'd') {
        Err(e) if e.is_empty() => return Ok(1),
        other => other?,
    };
    crate::text::run("du", |mut out| {
        use crate::text::Error::Usage;
        if opt.has(b'a') && opt.has(b's') {
            return Err(Usage("-a and -s are mutually exclusive"));
        }
        let max_depth = match opt.value {
            Some(v) => v
                .to_str()
                .and_then(|s| s.parse().ok())
                .ok_or(Usage("invalid maximum depth"))?,
            None if opt.has(b's') => 0,
            None => usize::MAX,
        };
        if opt.has(b's') && max_depth != 0 {
            return Err(Usage("-s conflicts with nonzero maximum depth"));
        }
        if opt.paths.is_empty() {
            allocation::push_in(a, &mut opt.paths, Path::new("."))?;
        }
        Ok(disk_usage(a, &mut out, &opt, max_depth)?)
    })
}

#[cfg(test)]
mod du_tests {
    use super::*;

    #[test]
    fn each_refusal_stops_before_a_partial_total_is_printed(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let d = td_fs::TempDir::new("du-admission")?;
        for n in 0..20 {
            fs::write(d.join(n.to_string()), b"x")?;
        }
        let args = [OsString::from("-bsc"), d.as_os_str().to_owned()];
        let opt = options(&Alloc::new(2), &args, "abcdhkmsx", b'd')?;
        for n in 0..256 {
            let mut out = Vec::new();
            match disk_usage(&Alloc::new(n), &mut out, &opt, 0) {
                Err(e) => {
                    assert_eq!(e.kind(), ErrorKind::OutOfMemory);
                    assert!(out.is_empty());
                }
                Ok(status) => {
                    assert_eq!(status, 0);
                    assert!(n > 20 && out.ends_with(b"\ttotal\n"));
                    return Ok(());
                }
            }
        }
        Err("all reservations should have succeeded".into())
    }
}

fn stat_format(format: &[u8], filesystem: bool) -> crate::text::Work<(bool, bool)> {
    let mut user = false;
    let mut group = false;
    let mut iter = format.iter().copied();
    while let Some(b) = iter.next() {
        if b != b'%' {
            continue;
        }
        match iter.next() {
            Some(b'%') => {}
            Some(c) if filesystem && b"nsSbfacdl".contains(&c) => {}
            Some(b'U') if !filesystem => user = true,
            Some(b'G') if !filesystem => group = true,
            Some(c) if !filesystem && b"aAbBdDfFtTghinosuXYZxyz".contains(&c) => {}
            Some(b'.')
                if !filesystem
                    && iter.next() == Some(b'9')
                    && matches!(iter.next(), Some(b'X' | b'Y' | b'Z')) => {}
            _ => return Err(crate::text::Error::Usage("invalid format")),
        }
    }
    Ok((user, group))
}

fn fields(
    w: &mut impl Write,
    p: &Path,
    m: &Metadata,
    format: &[u8],
    user: &Owner,
    group: &Owner,
) -> io::Result<()> {
    let mut iter = format.iter();
    while let Some(&b) = iter.next() {
        if b != b'%' {
            w.write_all(&[b])?;
            continue;
        }
        match iter.next().copied().ok_or(ErrorKind::InvalidInput)? {
            b'%' => w.write_all(b"%")?,
            b'a' => write!(w, "{:o}", m.mode() & 0o7777)?,
            b'A' => w.write_all(&mode(m))?,
            b'b' => write!(w, "{}", m.blocks())?,
            b'B' => write!(w, "512")?,
            b'd' => write!(w, "{}", m.dev())?,
            b'D' => write!(w, "{:x}", m.dev())?,
            b'f' => write!(w, "{:x}", m.mode())?,
            b't' => write!(w, "{:x}", td_fs::device_numbers(m.rdev()).0)?,
            b'T' => write!(w, "{:x}", td_fs::device_numbers(m.rdev()).1)?,
            b'F' => w.write_all(if m.is_dir() {
                b"directory"
            } else if m.is_symlink() {
                b"symbolic link"
            } else if m.is_file() && m.len() == 0 {
                b"regular empty file"
            } else if m.is_file() {
                b"regular file"
            } else if m.file_type().is_fifo() {
                b"fifo"
            } else if m.file_type().is_socket() {
                b"socket"
            } else if m.file_type().is_char_device() {
                b"character special file"
            } else {
                b"block special file"
            })?,
            b'g' => write!(w, "{}", m.gid())?,
            b'G' => group.write(w, m.gid())?,
            b'U' => user.write(w, m.uid())?,
            b'h' => write!(w, "{}", m.nlink())?,
            b'i' => write!(w, "{}", m.ino())?,
            b'n' => w.write_all(p.as_os_str().as_bytes())?,
            b'o' => write!(w, "{}", m.blksize())?,
            b's' => write!(w, "{}", m.len())?,
            b'u' => write!(w, "{}", m.uid())?,
            b'X' => write!(w, "{}", m.atime())?,
            b'Y' => write!(w, "{}", m.mtime())?,
            b'Z' => write!(w, "{}", m.ctime())?,
            b'.' if iter.next() == Some(&b'9') => {
                let (seconds, nanos) = match iter.next() {
                    Some(b'X') => (m.atime(), m.atime_nsec()),
                    Some(b'Y') => (m.mtime(), m.mtime_nsec()),
                    Some(b'Z') => (m.ctime(), m.ctime_nsec()),
                    _ => return Err(ErrorKind::InvalidInput.into()),
                };
                // A negative POSIX timestamp still has a positive nanosecond part.
                if seconds < 0 && nanos != 0 {
                    write!(w, "-{}.{:09}", -(seconds + 1), 1_000_000_000 - nanos)?;
                } else {
                    write!(w, "{seconds}.{nanos:09}")?;
                }
            }
            b'x' => time(w, m.atime())?,
            b'y' => time(w, m.mtime())?,
            b'z' => time(w, m.ctime())?,
            _ => return Err(ErrorKind::InvalidInput.into()),
        }
    }
    writeln!(w)
}

fn filesystem(p: &Path) -> io::Result<[u64; 15]> {
    use std::os::unix::fs::OpenOptionsExt;
    const O_PATH: i32 = 0o10000000;
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(O_PATH)
        .open(p)?;
    crate::sys::filesystem(&file)
}

fn filesystem_fields(w: &mut impl Write, p: &Path, fmt: &[u8], words: [u64; 15]) -> io::Result<()> {
    let [_, size, blocks, free, available, files, ffree, _, names, fragment, ..] = words;
    let available = available as i64;
    let mut iter = fmt.iter().copied();
    while let Some(b) = iter.next() {
        if b != b'%' {
            w.write_all(&[b])?;
            continue;
        }
        match iter.next().ok_or(ErrorKind::InvalidInput)? {
            b'%' => w.write_all(b"%")?,
            b'n' => w.write_all(p.as_os_str().as_bytes())?,
            b's' => write!(w, "{size}")?,
            b'S' => write!(w, "{}", if fragment == 0 { size } else { fragment })?,
            b'b' => write!(w, "{blocks}")?,
            b'f' => write!(w, "{free}")?,
            b'a' => write!(w, "{available}")?,
            b'c' => write!(w, "{files}")?,
            b'd' => write!(w, "{ffree}")?,
            b'l' => write!(w, "{names}")?,
            _ => return Err(ErrorKind::InvalidInput.into()),
        }
    }
    writeln!(w)
}

pub fn stat(a: &Alloc, args: &[OsString]) -> Status {
    if let Some(info) = crate::text::info(args, "stat", "[-Lf] [-c FORMAT] FILE...") {
        return info;
    }
    let opt = match options(a, args, "Lfc", b'c') {
        Err(e) if e.is_empty() => return Ok(1),
        result => result?,
    };
    crate::text::run("stat", |out| stat_rows(a, &opt, out))
}

fn stat_rows(a: &Alloc, opt: &Options<'_>, mut w: &mut dyn Write) -> crate::text::Work<u8> {
    if opt.paths.is_empty() {
        return Err(crate::text::Error::Usage(
            "usage: stat [-Lf] [-c FORMAT] FILE...",
        ));
    }
    const FILE: &[u8] = b"  File: %n\n  Size: %s\tBlocks: %b\t%F\nDevice: %d\tInode: %i\tLinks: %h\nAccess: (%a/%A)\tUid: %u\tGid: %g\nAccess: %x\nModify: %y\nChange: %z";
    const FS: &[u8] = b"  File: %n\nBlock size: %s\tFundamental: %S\nBlocks: Total: %b\tFree: %f\tAvailable: %a\nInodes: Total: %c\tFree: %d";
    let fs_mode = opt.has(b'f');
    let format = opt
        .value
        .map_or(if fs_mode { FS } else { FILE }, OsStrExt::as_bytes);
    let (need_user, need_group) = stat_format(format, fs_mode)?;
    let mut user = Owner::default();
    let mut group = Owner::default();
    let mut status = 0;
    for p in &opt.paths {
        let error = if fs_mode {
            match filesystem(p) {
                Ok(words) => {
                    filesystem_fields(&mut w, p, format, words)?;
                    continue;
                }
                Err(e) => e,
            }
        } else {
            match if opt.has(b'L') {
                p.metadata()
            } else {
                p.symlink_metadata()
            } {
                Ok(m) => {
                    if need_user {
                        user.lookup(a, true, m.uid(), false)?;
                    }
                    if need_group {
                        group.lookup(a, false, m.gid(), false)?;
                    }
                    fields(&mut w, p, &m, format, &user, &group)?;
                    continue;
                }
                Err(e) => e,
            }
        };
        if error.kind() == ErrorKind::OutOfMemory {
            return Err(error.into());
        }
        let _ = writeln!(io::stderr().lock(), "stat: {}: {error}", p.display());
        status = 1;
    }
    Ok(status)
}

#[cfg(test)]
mod stat_tests {
    use super::*;

    #[test]
    fn refusal_precedes_output_and_stops_the_command() -> Result<(), Box<dyn std::error::Error>> {
        let args = ["-c", "owner=%U:%G", "/dev/null", "/dev/null"].map(OsString::from);
        assert_eq!(stat(&Alloc::new(0), &args), Ok(1));
        let opt = options(&Alloc::UNLIMITED, &args, "Lfc", b'c')?;
        let mut out = Vec::new();
        match stat_rows(&Alloc::new(0), &opt, &mut out) {
            Err(crate::text::Error::Io(e)) => {
                assert_eq!(e.kind(), ErrorKind::OutOfMemory);
                assert!(out.is_empty());
            }
            // A build root without account mappings needs no name storage.
            Ok(0) => {
                let m = fs::metadata("/dev/null")?;
                assert_eq!(
                    out,
                    format!("owner={}:{}\n", m.uid(), m.gid())
                        .repeat(2)
                        .as_bytes()
                );
            }
            other => return Err(format!("unexpected stat result {other:?}").into()),
        }
        Ok(())
    }

    #[test]
    fn signed_available_blocks() -> io::Result<()> {
        let mut out = Vec::new();
        filesystem_fields(&mut out, Path::new("."), b"%a", [u64::MAX; 15])?;
        assert_eq!(out, b"-1\n");
        Ok(())
    }
}
