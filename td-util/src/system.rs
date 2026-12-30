//! System commands.

use crate::allocation::Alloc;
use crate::fileops::{each, invalid, options, Status};
use crate::sys;
use crate::text;
use std::ffi::{CStr, OsStr, OsString};
use std::fs::{File, OpenOptions};
use std::io::{self, IsTerminal, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

fn same_tty(input: &std::fs::File, path: &std::path::Path) -> io::Result<bool> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};

    let fd = input.metadata()?;
    let local = match path.metadata() {
        Ok(m) => m,
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(false)
        }
        Err(e) => return Err(e),
    };
    // An inherited PTY can have the same name in another devpts instance.
    Ok(local.file_type().is_char_device()
        && fd.dev() == local.dev()
        && fd.ino() == local.ino()
        && fd.rdev() == local.rdev())
}

fn tty_output(args: &[OsString], out: &mut impl Write) -> io::Result<u8> {
    use std::os::fd::AsFd;
    let mut silent = false;
    let mut end = false;
    for arg in args {
        match arg.as_bytes() {
            b"--" if !end => {
                end = true;
                continue;
            }
            b"--help" if !end => {
                writeln!(out, "Usage: tty [-s]")?;
                return Ok(0);
            }
            b"--version" if !end => {
                writeln!(out, "tty (td-util) 0.1.0")?;
                return Ok(0);
            }
            b"--silent" | b"--quiet" if !end => silent = true,
            [b'-', b's', rest @ ..] if !end && rest.iter().all(|&c| c == b's') => silent = true,
            _ => {
                crate::emit_err("usage: tty [-s]\n");
                return Ok(2);
            }
        }
    }
    let stdin = io::stdin();
    if silent {
        return Ok(u8::from(!stdin.is_terminal()));
    }
    if stdin.is_terminal() {
        let fd = std::fs::File::from(stdin.as_fd().try_clone_to_owned()?);
        let path = std::fs::read_link("/proc/self/fd/0")?;
        if path.is_absolute() && same_tty(&fd, &path)? {
            out.write_all(path.as_os_str().as_bytes())?;
            writeln!(out)?;
            return Ok(0);
        }
    }
    writeln!(out, "not a tty")?;
    Ok(1)
}

pub fn tty(_a: &Alloc, args: &[OsString]) -> Status {
    let mut out = io::stdout().lock();
    match tty_output(args, &mut out).and_then(|code| out.flush().map(|()| code)) {
        Ok(code) => Ok(code),
        Err(e) => {
            let _ = writeln!(io::stderr().lock(), "tty: {e}");
            Ok(3)
        }
    }
}

#[cfg(test)]
mod tty_tests {
    use super::*;
    #[test]
    fn tty_rejects_another_slave_and_a_vanished_device() -> Result<(), Box<dyn std::error::Error>> {
        use std::os::fd::AsRawFd;
        let first = td_pty::Pty::open()?;
        let second = td_pty::Pty::open()?;
        let input = first.peer()?;
        let other = second.peer()?;
        let link = |file: &std::fs::File| {
            std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()))
        };
        assert!(same_tty(&input, &link(&input)?)?);
        assert!(!same_tty(&input, &link(&other)?)?);
        assert!(!same_tty(
            &input,
            std::path::Path::new("/dev/null/missing")
        )?);
        Ok(())
    }
}

pub fn sync(_a: &Alloc, args: &[OsString]) -> Status {
    use std::fs::OpenOptions;
    use std::os::unix::fs::OpenOptionsExt;
    use std::path::Path;

    // Flags can follow a file. Validate them all before flushing any path.
    let mut parts = args.splitn(2, |arg| arg == "--");
    let before = parts.next().unwrap_or_default();
    let after = parts.next().unwrap_or_default();
    let option = |arg: &OsString| arg != "-" && arg.as_bytes().starts_with(b"-");
    let mut mode = None;
    for arg in before.iter().filter(|arg| option(arg)) {
        let flag = match arg.as_bytes() {
            b"-h" | b"--help" => {
                return crate::text::run("sync", |out| {
                    writeln!(out, "Usage: sync [-d|--data|-f|--file-system] [FILE...]")?;
                    Ok(0)
                });
            }
            b"-V" | b"--version" => {
                return crate::text::run("sync", |out| {
                    writeln!(out, "sync (td-util) 0.1.0")?;
                    Ok(0)
                });
            }
            b"-d" => b'd',
            b"-f" => b'f',
            long if long.starts_with(b"--") && b"--data".starts_with(long) => b'd',
            long if long.starts_with(b"--") && b"--file-system".starts_with(long) => b'f',
            _ => {
                let _ = writeln!(
                    io::stderr().lock(),
                    "sync: invalid option {}",
                    arg.display()
                );
                return Ok(1);
            }
        };
        if mode.is_some() {
            crate::emit_err("sync: specify at most one of -d and -f\n");
            return Ok(1);
        }
        mode = Some(flag);
    }
    let mut paths = before
        .iter()
        .filter(|arg| !option(arg))
        .chain(after)
        .peekable();
    if paths.peek().is_none() {
        if mode == Some(b'd') {
            crate::emit_err("sync: --data needs a file operand\n");
            return Ok(1);
        }
        if let Err(error) = sys::sync_all() {
            let _ = writeln!(io::stderr().lock(), "sync: {error}");
            return Ok(1);
        }
        return Ok(0);
    }
    let flush = |path: &Path| -> io::Result<()> {
        // Avoid waiting on FIFOs or acquiring a controlling terminal.
        const FLAGS: i32 = 0o4000 | 0o400; // O_NONBLOCK | O_NOCTTY
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(FLAGS)
            .open(path)
            .or_else(|error| {
                if error.kind() != io::ErrorKind::PermissionDenied {
                    return Err(error);
                }
                OpenOptions::new()
                    .write(true)
                    .custom_flags(FLAGS)
                    .open(path)
                    .map_err(|_| error)
            })?;
        match mode {
            Some(b'f') => sys::sync_mount(&file),
            Some(b'd') => file.sync_data(),
            _ => file.sync_all(),
        }
    };
    let mut status = 0;
    for arg in paths {
        let path = Path::new(arg);
        if let Err(error) = flush(path) {
            let _ = writeln!(io::stderr().lock(), "sync: {}: {error}", path.display());
            status = 1;
        }
    }
    Ok(status)
}

#[cfg(test)]
mod sync_tests {
    use super::*;
    #[test]
    fn sync_does_not_allocate_for_operands_or_diagnostics() -> std::io::Result<()> {
        let dir = td_fs::TempDir::new("sync-budget")?;
        let file = dir.join("example");
        std::fs::write(&file, b"keep")?;
        let arg = file.into_os_string();
        let no_growth = Alloc::new(0);
        assert_eq!(sync(&no_growth, &["--data".into(), arg.clone()]), Ok(0));
        for args in [
            vec![arg.clone(), "--bad".into()],
            vec!["-d".into()],
            vec!["-df".into(), arg.clone()],
            vec![dir.join("missing").into_os_string()],
        ] {
            assert_eq!(sync(&no_growth, &args), Ok(1));
        }
        assert_eq!(sync(&no_growth, &[arg]), Ok(0));
        Ok(())
    }
}

// /proc/self/mountinfo quotes whitespace and backslashes as octal escapes.
fn unquote<'a>(mut input: &[u8], out: &'a mut [u8]) -> io::Result<&'a [u8]> {
    let mut n = 0;
    while let Some((&first, rest)) = input.split_first() {
        let byte = if first == b'\\' {
            let Some((code, tail)) = rest.split_at_checked(3) else {
                return Err(io::ErrorKind::InvalidData.into());
            };
            input = tail;
            std::str::from_utf8(code)
                .ok()
                .and_then(|s| u8::from_str_radix(s, 8).ok())
                .ok_or(io::ErrorKind::InvalidData)?
        } else {
            input = rest;
            first
        };
        *out.get_mut(n).ok_or(io::ErrorKind::InvalidData)? = byte;
        n += 1;
    }
    out.get(..n).ok_or(io::ErrorKind::InvalidData.into())
}

struct Mount<'a> {
    id: &'a [u8],
    point: &'a [u8],
    kind: &'a [u8],
    source: &'a [u8],
}

fn mount(line: &[u8]) -> Option<Mount<'_>> {
    let mut fields = line.split(|b| *b == b' ');
    let id = fields.next()?;
    let point = fields.nth(3)?;
    fields.find(|value| *value == b"-")?;
    Some(Mount {
        id,
        point,
        kind: fields.next()?,
        source: fields.next()?,
    })
}

fn mounts(table: &[u8]) -> impl Iterator<Item = Mount<'_>> {
    table.split(|b| *b == b'\n').filter_map(mount)
}

impl<'a> Mount<'a> {
    fn decode(self, point: &'a mut [u8], source: &'a mut [u8]) -> io::Result<Self> {
        Ok(Mount {
            point: unquote(self.point, point)?,
            source: unquote(self.source, source)?,
            ..self
        })
    }
}

struct Units {
    human: bool,
    divisor: u64,
    inodes: bool,
    show_type: bool,
    all: bool,
    available_only: bool,
}

impl Units {
    fn amount(&self, out: &mut dyn Write, value: u128) -> io::Result<()> {
        if !self.human {
            return write!(out, "{}", value.div_ceil(u128::from(self.divisor)));
        }
        let mut scale = 1;
        let mut suffix = "";
        for unit in ["K", "M", "G", "T", "P", "E", "Z", "Y"] {
            if value < scale * 1024 {
                break;
            }
            scale *= 1024;
            suffix = unit;
        }
        if scale > 1 && value < 10 * scale {
            let tenths = (value * 10).div_ceil(scale);
            write!(out, "{}.{}{suffix}", tenths / 10, tenths % 10)
        } else {
            write!(out, "{}{suffix}", value.div_ceil(scale))
        }
    }

    fn display(
        &self,
        out: &mut dyn Write,
        m: Option<Mount<'_>>,
        stats: [u64; 15],
    ) -> io::Result<()> {
        let [_, size, blocks, free, available, files, ffree, _, _, fragment, ..] = stats;
        let (total, free, available, scale) = if self.inodes {
            (files, ffree, ffree, 1)
        } else {
            // The kernel can report negative f_bavail beyond the reserve.
            let available = if (available as i64) < 0 { 0 } else { available };
            (
                blocks,
                free,
                available,
                if fragment == 0 { size } else { fragment },
            )
        };
        if self.available_only {
            self.amount(out, u128::from(available) * u128::from(scale))?;
            return writeln!(out);
        }
        let m = m.ok_or(io::ErrorKind::InvalidData)?;
        let used = total.saturating_sub(free);
        out.write_all(m.source)?;
        if self.show_type {
            out.write_all(b" ")?;
            out.write_all(m.kind)?;
        }
        for count in [total, used, available] {
            out.write_all(b" ")?;
            self.amount(out, u128::from(count) * u128::from(scale))?;
        }
        let capacity = u128::from(used) + u128::from(available);
        if capacity == 0 {
            out.write_all(b" - ")?;
        } else {
            write!(out, " {}% ", (u128::from(used) * 100).div_ceil(capacity))?;
        }
        out.write_all(m.point)?;
        writeln!(out)
    }

    fn named(
        &self,
        a: &Alloc,
        out: &mut dyn Write,
        paths: &[&Path],
        table: &[u8],
    ) -> text::Work<u8> {
        let mut fields = Vec::new();
        let mut point = [0; 4096];
        let mut source = [0; 4096];
        let mut status = 0;
        for path in paths {
            let mut inspect = || -> text::Work<_> {
                let file = open_path(path)?;
                let stats = sys::filesystem(&file)?;
                let m = if self.available_only {
                    None
                } else {
                    Some(named_mount(a, &file, table, &mut fields)?)
                };
                Ok((m, stats))
            };
            let row = inspect().and_then(|(m, stats)| {
                let m = m.map(|m| m.decode(&mut point, &mut source)).transpose()?;
                Ok((m, stats))
            });
            match row {
                Ok((m, stats)) => self.display(out, m, stats)?,
                Err(e @ text::Error::Memory) => return Err(e),
                Err(e) => {
                    let _ = writeln!(io::stderr().lock(), "df: {}: {e}", path.display());
                    status = 1;
                }
            }
        }
        Ok(status)
    }

    fn list(
        &self,
        out: &mut dyn Write,
        table: &[u8],
        query: impl Fn(&Path) -> io::Result<[u64; 15]>,
    ) -> io::Result<()> {
        let mut point = [0; 4096];
        let mut source = [0; 4096];
        for m in mounts(table) {
            // A private or vanished mount must not hide subsequent entries.
            let Ok(m) = m.decode(&mut point, &mut source) else {
                continue;
            };
            let path = Path::new(OsStr::from_bytes(m.point));
            let Ok(stats) = query(path) else {
                continue;
            };
            let [_, _, blocks, ..] = stats;
            if self.all || blocks != 0 {
                self.display(out, Some(m), stats)?;
            }
        }
        Ok(())
    }
}

// O_PATH reports the filesystem of a file the caller cannot read, without
// triggering device I/O or blocking on a FIFO.
fn open_path(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(0o10000000)
        .open(path)
}

fn space_options<'a>(a: &Alloc, args: &'a [OsString]) -> text::Work<(Units, Vec<&'a Path>)> {
    let mut units = Units {
        human: false,
        divisor: 1024,
        inodes: false,
        show_type: false,
        all: false,
        available_only: false,
    };
    let mut paths = Vec::new();
    let mut end = false;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if end || !arg.as_bytes().starts_with(b"-") || arg == "-" {
            crate::allocation::push_in(a, &mut paths, Path::new(arg))?;
            continue;
        }
        let name = text::plain(arg)?;
        let block = match name {
            "--" => {
                end = true;
                continue;
            }
            "--output=avail" => {
                units.available_only = true;
                continue;
            }
            "-B" | "--block-size" => iter.next().and_then(|s| s.to_str()),
            flag if flag.starts_with("--block-size=") => flag.strip_prefix("--block-size="),
            flag if flag.starts_with("-B") => flag.strip_prefix("-B"),
            _ => {
                for flag in name.chars().skip(1) {
                    match flag {
                        'a' => units.all = true,
                        'P' => {}
                        'h' => units.human = true,
                        'T' => units.show_type = true,
                        'i' => units.inodes = true,
                        'm' | 'k' => {
                            units.human = false;
                            units.divisor = if flag == 'k' { 1024 } else { 1 << 20 };
                        }
                        _ => return Err(text::Error::Usage("unsupported df option")),
                    }
                }
                continue;
            }
        };
        units.divisor = block
            .and_then(|s| s.parse::<u64>().ok())
            .filter(|n| *n > 0)
            .ok_or(text::Error::Usage("invalid block size"))?;
        units.human = false;
    }
    if units.inodes {
        if units.available_only {
            return Err(text::Error::Usage("incompatible -i and --output=avail"));
        }
        units.divisor = 1;
    }
    Ok((units, paths))
}

fn proc_bytes(a: &Alloc, path: &Path, limit: usize, bytes: &mut Vec<u8>) -> text::Work {
    bytes.clear();
    text::chunks(&mut File::open(path)?, |part| {
        if part.len() > limit.saturating_sub(bytes.len()) {
            return Err(io::Error::from(io::ErrorKind::InvalidData).into());
        }
        crate::allocation::extend_from_slice_in(a, bytes, part)?;
        Ok(true)
    })
}

fn named_mount<'a>(
    a: &Alloc,
    file: &File,
    table: &'a [u8],
    fields: &mut Vec<u8>,
) -> text::Work<Mount<'a>> {
    let mut buffer = [0; 32];
    let mut tail = &mut buffer[..];
    write!(tail, "/proc/self/fdinfo/{}", file.as_raw_fd())?;
    let spare = tail.len();
    let info = buffer
        .get(..buffer.len() - spare)
        .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidData))?;
    proc_bytes(a, Path::new(OsStr::from_bytes(info)), 65536, fields)?;
    let id = fields
        .split(|b| *b == b'\n')
        .find_map(|line| line.strip_prefix(b"mnt_id:"))
        .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidData))?
        .trim_ascii();
    Ok(mounts(table)
        .find(|m| m.id == id)
        .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?)
}

pub fn df(a: &Alloc, args: &[OsString]) -> Status {
    if let Some(info) = text::info(
        args,
        "df",
        "[-ahiPkmT] [-B N | --block-size=N] [--output=avail] [FILE...]",
    ) {
        return info;
    }
    text::run("df", |out| {
        let (units, paths) = space_options(a, args)?;
        let mut table = Vec::new();
        // An installer's named availability query must work before procfs.
        if !units.available_only || paths.is_empty() {
            proc_bytes(a, Path::new("/proc/self/mountinfo"), 16 << 20, &mut table)?;
        }
        if units.available_only {
            writeln!(out, "Avail")?;
        } else {
            let size = match (units.inodes, units.human, units.divisor) {
                (true, _, _) => "Inodes IUsed IFree IUse%",
                (_, true, _) => "Size Used Avail Use%",
                (_, _, 1024) => "1K-blocks Used Available Use%",
                (_, _, 1) => "1B-blocks Used Available Use%",
                (_, _, 1048576) => "1M-blocks Used Available Use%",
                _ => "Blocks Used Available Use%",
            };
            writeln!(
                out,
                "Filesystem {}{size} Mounted on",
                if units.show_type { "Type " } else { "" }
            )?;
        }
        if paths.is_empty() {
            units.list(out, &table, |path| sys::filesystem(&open_path(path)?))?;
            return Ok(0);
        }
        units.named(a, out, &paths, &table)
    })
}

#[cfg(test)]
mod df_tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]
    use super::*;
    static HEAP: Alloc = Alloc::UNLIMITED;

    #[test]
    fn no_operands_skip_vanished_and_malformed_entries_between_live_mounts() {
        let args = ["-aT".into()];
        let (units, paths) = space_options(&HEAP, &args).unwrap();
        let table = b"1 0 0:1 / / rw - type before rw\n\
                      2 0 0:1 / /dev/null/vanished rw - type gone rw\n\
                      6 0 0:1 / /private rw - type restricted rw\n\
                      3 0 0:1 / /bad\\xxx rw - type malformed rw\n\
                      4 0 0:1 / / rw - type bad\\xxx rw\n\
                      5 0 0:1 / / rw - type after rw\n";
        let mut output = Vec::new();
        assert_eq!(paths.len(), 0);
        units
            .list(&mut output, table, |path| {
                if path == Path::new("/private") {
                    return Err(io::ErrorKind::PermissionDenied.into());
                }
                sys::filesystem(&open_path(path)?)
            })
            .unwrap();
        let rows = std::str::from_utf8(&output)
            .unwrap()
            .lines()
            .collect::<Vec<_>>();
        assert_eq!(rows.len(), 2);
        assert!(rows[0].starts_with("before type "));
        assert!(rows[1].starts_with("after type "));
    }

    #[test]
    fn reserved_blocks_do_not_wrap_available_or_reduce_usage() {
        let stats = [0, 4096, 16, 1, u64::MAX, 5, 2, 0, 0, 1024, 0, 0, 0, 0, 0];
        for (flags, expected) in [
            ("-k", "disk 16 15 0 100% /\n"),
            ("-h", "disk 16K 15K 0 100% /\n"),
            ("-i", "disk 5 3 2 60% /\n"),
        ] {
            let (units, _) = space_options(&HEAP, &[flags.into()]).unwrap();
            let mut output = Vec::new();
            let m = mount(b"1 0 0:1 / / rw - ext4 disk rw").unwrap();
            units.display(&mut output, Some(m), stats).unwrap();
            assert_eq!(output, expected.as_bytes());
        }
    }

    #[test]
    fn named_queries_propagate_fdinfo_refusal_before_the_next_operand() {
        let args = ["/".into(), "/".into()];
        let (units, paths) = space_options(&HEAP, &args).unwrap();
        let mut table = Vec::new();
        proc_bytes(
            &HEAP,
            Path::new("/proc/self/mountinfo"),
            16 << 20,
            &mut table,
        )
        .unwrap();
        let mut output = Vec::new();
        let result = units.named(&Alloc::new(0), &mut output, &paths, &table);
        assert!(matches!(result, Err(text::Error::Memory)), "{result:?}");
        assert!(output.is_empty());
        assert!(matches!(
            units.named(&HEAP, &mut output, &paths, &table),
            Ok(0)
        ));
        assert_eq!(output.iter().filter(|&&b| b == b'\n').count(), 2);
    }

    #[test]
    fn operands_and_proc_reads_respect_the_allowance_and_limit() {
        let args = [".".into()];
        assert!(matches!(
            space_options(&Alloc::new(0), &args),
            Err(text::Error::Memory)
        ));
        assert!(space_options(&Alloc::new(1), &args).is_ok());
        let dir = td_fs::TempDir::new("df-limit").unwrap();
        let path = dir.join("mounts");
        std::fs::write(&path, b"abcd").unwrap();
        let mut bytes = Vec::new();
        assert!(matches!(
            proc_bytes(&Alloc::new(0), &path, 4, &mut bytes),
            Err(text::Error::Memory)
        ));
        assert!(
            matches!(proc_bytes(&HEAP, &path, 3, &mut bytes), Err(text::Error::Io(e)) if e.kind() == io::ErrorKind::InvalidData)
        );
        proc_bytes(&Alloc::new(1), &path, 4, &mut bytes).unwrap();
        assert_eq!(bytes, b"abcd");
        proc_bytes(&Alloc::new(0), &path, 4, &mut bytes).unwrap();
        assert_eq!(bytes, b"abcd");
    }

    #[test]
    fn filesystem_words_and_mount_table_match_real_files() {
        let root = td_fs::TempDir::new("td-util-df").unwrap();
        let dir = root.path();
        let [_, size, blocks, free, _, ..] = sys::filesystem(&open_path(dir).unwrap()).unwrap();
        assert!(size > 0 && blocks >= free);
        let mut out = [0; 20];
        assert_eq!(unquote(br"one\040two\134", &mut out).unwrap(), b"one two\\");
        let m = mount(b"42 1 0:1 / /tmp rw shared:12 - tmpfs tmpfs rw").unwrap();
        assert_eq!(
            (m.id, m.point, m.kind),
            (b"42".as_slice(), b"/tmp".as_slice(), b"tmpfs".as_slice())
        );
        for (units, scale) in [("--block-size=1", 1), ("-k", 1024)] {
            let args = [
                units.into(),
                "--output=avail".into(),
                "--".into(),
                dir.into(),
            ];
            let (parsed, paths) = space_options(&HEAP, &args).unwrap();
            assert!(parsed.available_only);
            assert_eq!(parsed.divisor, scale);
            assert_eq!(paths, [dir]);
            let mut line = Vec::new();
            parsed
                .display(
                    &mut line,
                    None,
                    sys::filesystem(&open_path(dir).unwrap()).unwrap(),
                )
                .unwrap();
            assert!(std::str::from_utf8(&line)
                .unwrap()
                .trim()
                .parse::<u64>()
                .is_ok());
        }
        assert_eq!(df(&HEAP, &["-h".into(), dir.into()]), Ok(0));
    }
}

#[cfg(test)]
mod mkfifo_tests {
    use super::*;

    #[test]
    fn mkfifo_stops_on_operand_refusal_without_returning_an_empty_diagnostic() -> io::Result<()> {
        let dir = td_fs::TempDir::new("mkfifo-refusal")?;
        let path = dir.join("fifo");
        assert_eq!(
            mkfifo(&Alloc::new(0), &[path.clone().into_os_string()]),
            Ok(1)
        );
        assert!(!path.exists());
        Ok(())
    }
}

fn node_path<'a>(path: &Path, raw: &'a mut [u8; 4096]) -> io::Result<&'a CStr> {
    let bytes = path.as_os_str().as_bytes();
    let buf = raw
        .get_mut(..=bytes.len())
        .ok_or(io::ErrorKind::InvalidInput)?;
    let (last, name) = buf.split_last_mut().ok_or(io::ErrorKind::InvalidInput)?;
    name.copy_from_slice(bytes);
    *last = 0;
    CStr::from_bytes_with_nul(buf).map_err(|_| io::ErrorKind::InvalidInput.into())
}

fn mode(a: &Alloc, spec: Option<&OsStr>) -> Result<Option<u32>, String> {
    let Some(spec) = spec else {
        return Ok(None);
    };
    let invalid_mode = || invalid(a, "expected file permission bits");
    let spec = spec.to_str().ok_or_else(invalid_mode)?;
    let bits = match crate::fileattr::parse_mode(spec) {
        Ok(bits) => bits,
        Err(()) => {
            let mask = if spec
                .split(',')
                .any(|part| part.starts_with(['+', '-', '=']))
            {
                crate::tar::process_umask().map_err(|e| invalid(a, e))?
            } else {
                0
            };
            crate::fileattr::symbolic(spec, 0o666, false, mask).ok_or_else(invalid_mode)?
        }
    };
    if bits > 0o777 {
        return Err(invalid_mode());
    }
    Ok(Some(bits))
}

pub fn mkfifo(a: &Alloc, args: &[OsString]) -> Status {
    if let Some(info) = crate::text::info(args, "mkfifo", "[-m MODE] PATH...") {
        return info;
    }
    let operands = options(a, args, "m", b'm').and_then(|opt| {
        if opt.paths.is_empty() {
            return Err(invalid(a, "usage: mkfifo [-m MODE] PATH..."));
        }
        Ok((opt.paths, mode(a, opt.value)?))
    });
    match operands {
        Err(msg) if msg.is_empty() => Ok(1),
        Err(msg) => Err(msg),
        Ok((paths, permissions)) => each(&paths, "mkfifo", |path| {
            sys::make_fifo(node_path(path, &mut [0; 4096])?, permissions)
        }),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Node {
    Fifo,
    Device(sys::DeviceKind, u32),
}

fn parse_node<'a>(
    a: &Alloc,
    args: &'a [OsString],
) -> Result<(&'a Path, Node, Option<u32>), String> {
    let opt = options(a, args, "m", b'm')?;
    let permissions = mode(a, opt.value)?;
    let number = |p: &Path| {
        p.to_str()
            .and_then(|s| s.parse::<u32>().ok())
            .ok_or_else(|| invalid(a, "invalid device number"))
    };
    let (path, node) = match opt.paths.as_slice() {
        [path, ty] if ty.as_os_str() == "p" => (*path, Node::Fifo),
        [path, ty, major, minor] => {
            let kind = match ty.to_str() {
                Some("c" | "u") => sys::DeviceKind::Character,
                Some("b") => sys::DeviceKind::Block,
                _ => {
                    return Err(invalid(
                        a,
                        "expected a block (b) or character (c, u) device",
                    ))
                }
            };
            let packed =
                crate::devt::encode(number(major)?, number(minor)?).map_err(|e| invalid(a, e))?;
            let device = u32::try_from(packed).map_err(|_| invalid(a, "invalid device number"))?;
            (*path, Node::Device(kind, device))
        }
        _ => return Err(invalid(a, "usage: mknod [-m MODE] PATH TYPE [MAJOR MINOR]")),
    };
    Ok((path, node, permissions))
}

pub fn mknod(a: &Alloc, args: &[OsString]) -> Status {
    if let Some(info) = crate::text::info(args, "mknod", "[-m MODE] PATH {p|b|c|u} [MAJOR MINOR]") {
        return info;
    }
    let (path, node, permissions) = match parse_node(a, args) {
        Err(msg) if msg.is_empty() => return Ok(1),
        result => result?,
    };
    each(&[path], "mknod", |path| {
        let mut raw = [0; 4096];
        let path = node_path(path, &mut raw)?;
        match node {
            Node::Fifo => sys::make_fifo(path, permissions),
            Node::Device(kind, device) => sys::make_device(path, permissions, kind, device),
        }
    })
}

#[cfg(test)]
mod mknod_tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    static HEAP: Alloc = Alloc::UNLIMITED;

    #[test]
    fn parses_nodes_without_creating_devices() {
        for (args, node, permissions) in [
            (&["node", "p"][..], Node::Fifo, None),
            (
                &["-m", "660", "node", "b", "7", "9"],
                Node::Device(sys::DeviceKind::Block, 0x709),
                Some(0o660),
            ),
            (
                &["node", "c", "1", "3"],
                Node::Device(sys::DeviceKind::Character, 0x103),
                None,
            ),
            (
                &["--mode=640", "node", "u", "259", "1024"],
                Node::Device(sys::DeviceKind::Character, 0x41_0300),
                Some(0o640),
            ),
        ] {
            let args: Vec<_> = args.iter().map(OsString::from).collect();
            assert_eq!(
                parse_node(&HEAP, &args).unwrap(),
                (Path::new("node"), node, permissions)
            );
        }
        assert_eq!(sys::DeviceKind::Character as usize, 0o020000);
        assert_eq!(sys::DeviceKind::Block as usize, 0o060000);
    }

    #[test]
    fn range_diagnostics_require_an_allocation_allowance() {
        for (major, minor) in [("4096", "0"), ("0", "1048576")] {
            let dir = td_fs::TempDir::new("mknod-budget").unwrap();
            let path = dir.join("device");
            let args = [
                path.clone().into_os_string(),
                "b".into(),
                major.into(),
                minor.into(),
            ];
            let result = parse_node(&Alloc::new(1), &args);
            assert!(matches!(&result, Err(s) if s.is_empty()), "{result:?}");
            for attempts in 0..=1 {
                assert_eq!(mknod(&Alloc::new(attempts), &args), Ok(1));
            }
            let error = mknod(&HEAP, &args).unwrap_err();
            assert!(error.contains("does not fit"), "{error}");
            assert!(path.symlink_metadata().is_err());
        }
    }
}

const SIGNALS: &[&str] = &[
    "0", "HUP", "INT", "QUIT", "ILL", "TRAP", "ABRT", "BUS", "FPE", "KILL", "USR1", "SEGV", "USR2",
    "PIPE", "ALRM", "TERM", "STKFLT", "CHLD", "CONT", "STOP", "TSTP", "TTIN", "TTOU", "URG",
    "XCPU", "XFSZ", "VTALRM", "PROF", "WINCH", "IO", "PWR", "SYS",
];

fn signal_number(s: &str) -> Option<u8> {
    if let Ok(n @ 0..=64) = s.parse::<u8>() {
        return Some(n);
    }
    let name = if s.get(..3).is_some_and(|p| p.eq_ignore_ascii_case("SIG")) {
        s.get(3..).unwrap_or_default()
    } else {
        s
    };
    if name.eq_ignore_ascii_case("POLL") {
        return Some(29);
    }
    if name.eq_ignore_ascii_case("EXIT") {
        return Some(0);
    }
    if let (Some(prefix), Some(offset)) = (name.get(..5), name.get(5..)) {
        if prefix.eq_ignore_ascii_case("RTMIN") {
            let delta = if offset.is_empty() {
                0
            } else {
                offset.strip_prefix('+')?.parse::<u8>().ok()?
            };
            return (delta <= 30).then(|| 34 + delta);
        }
        if prefix.eq_ignore_ascii_case("RTMAX") {
            let delta = if offset.is_empty() {
                0
            } else {
                offset.strip_prefix('-')?.parse::<u8>().ok()?
            };
            return (delta <= 30).then(|| 64 - delta);
        }
    }
    SIGNALS
        .iter()
        .position(|v| v.eq_ignore_ascii_case(name))
        .map(|n| n as u8)
}

fn signal(a: &Alloc, s: &str) -> Result<u8, String> {
    signal_number(s).ok_or_else(|| invalid(a, format_args!("unknown signal {s}")))
}

fn process_argument<'a>(a: &Alloc, value: &'a OsStr) -> Result<&'a str, String> {
    text::plain(value).map_err(|e| invalid(a, e))
}

pub fn kill(a: &Alloc, args: &[OsString]) -> Status {
    match kill_command(a, args) {
        Err(e) if e.is_empty() => Ok(1),
        result => result,
    }
}

fn list_name(out: &mut dyn Write, n: u8) -> text::Work {
    match n {
        34 => writeln!(out, "RTMIN")?,
        35..=49 => writeln!(out, "RTMIN+{}", n - 34)?,
        50..=63 => writeln!(out, "RTMAX-{}", 64 - n)?,
        64 => writeln!(out, "RTMAX")?,
        _ => writeln!(
            out,
            "{}",
            SIGNALS
                .get(usize::from(n))
                .ok_or(text::Error::Usage("unknown signal"))?
        )?,
    }
    Ok(())
}

fn list_signals(out: &mut dyn Write, mut args: &[OsString]) -> text::Work<u8> {
    if let Some((dash, rest)) = args.split_first() {
        if dash == "--" {
            args = rest;
        }
    }
    if args.is_empty() {
        for n in (1..=31).chain(34..=64) {
            write!(out, "{n} ")?;
            list_name(out, n)?;
        }
    }
    for arg in args {
        let value = text::plain(arg)?;
        if let Ok(n) = value.parse::<u8>() {
            list_name(out, if n > 128 { n - 128 } else { n })?;
        } else {
            let number = signal_number(value).ok_or(text::Error::Usage("unknown signal"))?;
            writeln!(out, "{number}")?;
        }
    }
    Ok(0)
}

fn kill_command(a: &Alloc, mut args: &[OsString]) -> Status {
    if let Some(info) = crate::text::info(
        args,
        "kill",
        "[-s SIGNAL | -n NUMBER | -SIGNAL] [--] PID... | -l | -L | -t",
    ) {
        return info;
    }
    let mut sig = 15;
    if let Some((option, rest)) = args.split_first() {
        match process_argument(a, option)? {
            "-l" | "-L" | "-t" | "--list" | "--table" => {
                return text::run("kill", |out| list_signals(out, rest));
            }
            "-s" | "-n" | "--signal" => {
                let (s, rest) = rest
                    .split_first()
                    .ok_or_else(|| invalid(a, "missing signal"))?;
                sig = signal(a, process_argument(a, s)?)?;
                args = rest;
            }
            "--" => {}
            other if other.starts_with('-') => {
                let direct = other.strip_prefix('-').unwrap_or_default();
                // Prefer a complete signal name, including -stop and -sigterm.
                sig = match signal_number(direct) {
                    Some(n) => n,
                    None => signal(
                        a,
                        other
                            .strip_prefix("--signal=")
                            .or_else(|| other.strip_prefix("-s"))
                            .or_else(|| other.strip_prefix("-n"))
                            .unwrap_or(direct),
                    )?,
                };
                args = rest;
            }
            _ => {}
        }
    }
    if let Some((dash, rest)) = args.split_first() {
        if dash == "--" {
            args = rest;
        }
    }
    if args.is_empty() {
        return Err(invalid(a, "usage: kill [-SIGNAL] [--] PID..."));
    }
    let pid = |arg: &OsString| {
        process_argument(a, arg)?
            .parse::<i32>()
            .map_err(|_| invalid(a, "invalid process ID"))
    };
    for arg in args {
        pid(arg)?;
    }
    let mut status = 0;
    for arg in args {
        let target = pid(arg)?;
        if let Err(e) = sys::send_signal(target, sig) {
            let _ = writeln!(io::stderr().lock(), "kill: {target}: {e}");
            status = 1;
        }
    }
    Ok(status)
}

#[cfg(test)]
mod kill_tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]
    use super::*;
    static HEAP: Alloc = Alloc::UNLIMITED;

    #[test]
    fn invalid_arguments_handle_refusal_without_an_empty_diagnostic() {
        let a = Alloc::new(0);
        let bad = OsStr::from_bytes(b"\xff").to_owned();
        assert_eq!(kill(&a, &["-0".into(), bad]), Ok(1));
        assert_eq!(kill(&a, &["-l".into(), "unknown".into()]), Ok(1));
        assert_eq!(kill(&a, &["-0".into(), "1oops".into()]), Ok(1));
    }

    #[test]
    fn probes_check_signal_names_and_pids() {
        assert_eq!(signal(&HEAP, "sigterm"), Ok(15));
        assert_eq!(signal(&HEAP, "KILL"), Ok(9));
        assert!(signal(&HEAP, "65").is_err());
        assert_eq!(
            kill(&HEAP, &["-0".into(), std::process::id().to_string().into()]),
            Ok(0)
        );
        assert!(kill(&HEAP, &["-0".into(), "1oops".into()]).is_err());
    }
}

fn duration(a: &Alloc, s: &str) -> Result<Duration, String> {
    match crate::sleep::parse(s) {
        Ok(value) if value != Duration::MAX => Ok(value),
        _ => Err(invalid(a, "invalid time interval")),
    }
}

fn supervise(a: &Alloc, mut args: &[OsString]) -> Status {
    let mut preserve = false;
    let mut foreground = false;
    let mut verbose = false;
    let mut sig = 15;
    let mut grace = None;
    while let Some((arg, rest)) = args.split_first() {
        let option = process_argument(a, arg)?;
        if !option.starts_with('-') {
            break;
        }
        args = rest;
        match option {
            "--" => break,
            "--preserve-status" => preserve = true,
            "--foreground" => foreground = true,
            "-v" | "--verbose" => verbose = true,
            "-s" | "--signal" | "-k" | "--kill-after" => {
                let (value, rest) = args
                    .split_first()
                    .ok_or_else(|| invalid(a, "missing option value"))?;
                args = rest;
                if matches!(option, "-s" | "--signal") {
                    sig = signal(a, process_argument(a, value)?)?;
                } else {
                    grace = Some(duration(a, process_argument(a, value)?)?);
                }
            }
            other => {
                if let Some(s) = other
                    .strip_prefix("--signal=")
                    .or_else(|| other.strip_prefix("-s"))
                {
                    sig = signal(a, s)?;
                } else if let Some(s) = other
                    .strip_prefix("--kill-after=")
                    .or_else(|| other.strip_prefix("-k"))
                {
                    grace = Some(duration(a, s)?);
                } else {
                    return Err(invalid(a, "unknown timeout option"));
                }
            }
        }
    }
    let (limit, rest) = args
        .split_first()
        .ok_or_else(|| invalid(a, "expected DURATION COMMAND [ARG]..."))?;
    wait(
        a,
        rest,
        Timed {
            limit: duration(a, process_argument(a, limit)?)?,
            grace,
            sig,
            foreground,
            preserve,
            verbose,
        },
    )
}

struct Timed {
    limit: Duration,
    grace: Option<Duration>,
    sig: u8,
    foreground: bool,
    preserve: bool,
    verbose: bool,
}

fn deliver(pid: i32, group: bool, sig: u8) -> io::Result<()> {
    let send = |target| match sys::send_signal(target, sig) {
        Err(e) if e.raw_os_error() == Some(3) => Ok(()),
        other => other,
    };
    // Address the unreaped child even if it left the group.
    let direct = send(pid);
    if group {
        send(0)?;
    }
    direct
}

fn wait(a: &Alloc, args: &[OsString], plan: Timed) -> Status {
    let (name, argv) = args
        .split_first()
        .ok_or_else(|| invalid(a, "missing command"))?;
    if matches!(plan.sig, 32 | 33) {
        return Err(invalid(a, "reserved signal"));
    }
    let mut command = Command::new(name);
    command.args(argv);
    let group = !plan.foreground;
    if group && sys::current_group().map_err(|e| invalid(a, e))? != std::process::id() as i32 {
        sys::own_group().map_err(|e| invalid(a, e))?;
    }
    let previous =
        sys::block_timeout(if group { plan.sig } else { 0 }).map_err(|e| invalid(a, e))?;
    sys::restore_on_exec(&mut command, previous);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(e) => {
            let _ = writeln!(io::stderr().lock(), "timeout: {}: {e}", name.display());
            return Ok(if e.kind() == io::ErrorKind::NotFound {
                127
            } else {
                126
            });
        }
    };
    let pid = child.id() as i32;
    let mut started = Instant::now();
    let mut limit = plan.limit;
    let mut expired = false;
    let result = (|| -> io::Result<u8> {
        loop {
            if let Some(status) = child.try_wait()? {
                // Interactive shells distinguish interruption from an exit of 130.
                if !expired {
                    if let Some(sig @ (1 | 2 | 15)) = status.signal() {
                        if sys::unblock_cancellation(previous, sig as u8).is_ok() {
                            let _ = sys::send_signal(std::process::id() as i32, sig as u8);
                        }
                    }
                }
                return Ok(if expired && !plan.preserve {
                    124
                } else {
                    status
                        .code()
                        .unwrap_or_else(|| 128 + status.signal().unwrap_or_default())
                        as u8
                });
            }
            let remaining = (!limit.is_zero()).then(|| limit.saturating_sub(started.elapsed()));
            let sent = if remaining == Some(Duration::ZERO) {
                let sig = if expired { 9 } else { plan.sig };
                limit = if !expired && sig != 9 {
                    plan.grace.unwrap_or_default()
                } else {
                    Duration::ZERO
                };
                expired = true;
                started = Instant::now();
                sig
            } else if let Some(sig) = sys::wait_timeout(remaining)? {
                sig
            } else {
                continue;
            };
            if plan.verbose {
                let _ = writeln!(
                    io::stderr().lock(),
                    "timeout: sending signal {sent} to {}",
                    name.display()
                );
            }
            deliver(pid, group, sent)?;
            if !matches!(sent, 0 | 9 | 18..=22) {
                deliver(pid, group, 18)?;
            }
        }
    })();
    match result {
        Ok(code) => Ok(code),
        Err(e) => {
            let _ = child.kill();
            let _ = child.wait();
            Err(invalid(a, e))
        }
    }
}

pub fn timeout(a: &Alloc, args: &[OsString]) -> Status {
    if let Some(info) = crate::text::info(args, "timeout", "[OPTIONS] DURATION COMMAND [ARG...]") {
        return info;
    }
    match supervise(a, args) {
        Ok(code) => Ok(code),
        Err(problem) if problem.is_empty() => Ok(125),
        Err(problem) => {
            let _ = writeln!(io::stderr().lock(), "timeout: {problem}");
            Ok(125)
        }
    }
}

#[cfg(test)]
mod timeout_tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]
    use super::*;
    static HEAP: Alloc = Alloc::UNLIMITED;

    #[test]
    fn intervals_and_timeouts() {
        assert_eq!(timeout(&Alloc::new(0), &["bad".into()]), Ok(125));
        assert_eq!(duration(&HEAP, ".5m"), Ok(Duration::from_secs(30)));
        for bad in ["-1", "NaN", "inf", "+infd", "INFINITY", "1w", ""] {
            assert!(duration(&HEAP, bad).is_err());
        }
    }
}
