//! Shared streaming I/O for byte-oriented commands.
use crate::allocation::{self, Alloc};
use std::ffi::{OsStr, OsString};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;

pub type Status = Result<u8, String>;

pub fn yes(a: &Alloc, args: &[OsString]) -> Status {
    match args {
        [arg] if arg == "--help" => {
            crate::emit(
                "Usage: yes [STRING...]\nRepeat the arguments or y until the output closes.\n",
            )?;
            return Ok(0);
        }
        [arg] if arg == "--version" => {
            crate::emit("yes (td-util) 0.1.0\n")?;
            return Ok(0);
        }
        _ => {}
    }
    let args = match args {
        [sep, rest @ ..] if sep == "--" => rest,
        _ => args,
    };
    let mut block = Vec::new();
    let mut add =
        |s: &[u8]| allocation::extend_from_slice_in(a, &mut block, s).map_err(|_| String::new());
    if args.is_empty() {
        add(b"y")?;
    }
    for (i, arg) in args.iter().enumerate() {
        if i > 0 {
            add(b" ")?;
        }
        add(arg.as_bytes())?;
    }
    add(b"\n")?;
    let mut buf = [0u8; 8192];
    let bytes = if block.len() <= buf.len() {
        let n = buf.len() / block.len() * block.len();
        for part in buf.chunks_exact_mut(block.len()) {
            part.copy_from_slice(&block);
        }
        buf.get(..n).unwrap_or(&block)
    } else {
        &block
    };
    let mut out = io::stdout().lock();
    loop {
        if let Err(e) = out.write_all(bytes) {
            if e.kind() == io::ErrorKind::BrokenPipe {
                return Ok(0);
            }
            return Err(allocation::format_in(a, format_args!("{e}")).unwrap_or_default());
        }
    }
}

pub type Work<T = ()> = Result<T, Error>;
#[derive(Debug)]
pub enum Error {
    Io(io::Error),
    Input(io::Error),
    Usage(&'static str),
    Memory,
}
impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}
impl From<allocation::Error> for Error {
    fn from(_: allocation::Error) -> Self {
        Self::Memory
    }
}
impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Usage(s) => f.write_str(s),
            Self::Memory => f.write_str("out of memory"),
            Self::Io(e) | Self::Input(e) => e.fmt(f),
        }
    }
}

pub fn run(name: &str, op: impl FnOnce(&mut dyn Write) -> Work<u8>) -> Status {
    let mut out = io::stdout().lock();
    report(name, || {
        let status = op(&mut out)?;
        out.flush()?;
        Ok(status)
    })
}

fn report(name: &str, op: impl FnOnce() -> Work<u8>) -> Status {
    match op() {
        Ok(code) => Ok(code),
        Err(Error::Io(e)) if name != "expr" && e.kind() == io::ErrorKind::BrokenPipe => Ok(0),
        Err(e) => {
            let _ = writeln!(io::stderr().lock(), "{name}: {e}");
            Ok(match (name, e) {
                ("expr", Error::Usage(_)) => 2,
                ("expr", _) => 3,
                _ => 1,
            })
        }
    }
}

pub fn plain(a: &OsStr) -> Work<&str> {
    a.to_str().ok_or(Error::Usage("invalid option or number"))
}

fn open_files(
    applet: &str,
    paths: &[OsString],
    mut use_input: impl FnMut(&OsStr, &mut dyn Read) -> Work,
) -> Work<u8> {
    // A regular output can also be an input by hard link or redirection.
    // Use the open descriptors even when /proc is unavailable.
    use std::os::fd::{AsFd, BorrowedFd};
    use std::os::unix::fs::MetadataExt;
    let metadata =
        |fd: BorrowedFd<'_>| -> io::Result<_> { File::from(fd.try_clone_to_owned()?).metadata() };
    let output = if applet == "cat" {
        let m = metadata(io::stdout().as_fd())?;
        m.is_file().then_some((m.dev(), m.ino()))
    } else {
        None
    };
    let same = |m: std::fs::Metadata| output == Some((m.dev(), m.ino()));
    let implicit = paths.is_empty().then_some(OsStr::new("-"));
    let mut status = 0;
    for path in paths.iter().map(OsString::as_os_str).chain(implicit) {
        if path == "-" {
            if output.is_some() && same(metadata(io::stdin().as_fd())?) {
                let _ = writeln!(
                    io::stderr().lock(),
                    "{applet}: standard input is output file"
                );
                status = 1;
            } else {
                use_input(path, &mut io::stdin().lock())?;
            }
        } else {
            match File::open(path) {
                Ok(file) if output.is_some() && same(file.metadata()?) => {
                    let _ = writeln!(
                        io::stderr().lock(),
                        "{applet}: {}: input is output file",
                        path.display()
                    );
                    status = 1;
                }
                Ok(mut file) => use_input(path, &mut file)?,
                Err(e) => {
                    let _ = writeln!(io::stderr().lock(), "{applet}: {}: {e}", path.display());
                    status = 1;
                }
            }
        }
    }
    Ok(status)
}

pub fn files(
    applet: &str,
    paths: &[OsString],
    mut use_input: impl FnMut(&OsStr, &mut dyn Read) -> Work,
) -> Work<u8> {
    let mut read_failed = false;
    let status = open_files(applet, paths, |path, input| match use_input(path, input) {
        Err(Error::Input(error)) => {
            let _ = writeln!(io::stderr().lock(), "{applet}: {}: {error}", path.display());
            read_failed = true;
            Ok(())
        }
        other => other,
    })?;
    Ok(if read_failed { 1 } else { status })
}

pub fn chunks(input: &mut dyn Read, mut accept: impl FnMut(&[u8]) -> Work<bool>) -> Work {
    let mut buf = [0u8; 32768];
    loop {
        match input.read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => {
                if !accept(buf.get(..n).ok_or(Error::Usage("invalid read"))?)? {
                    return Ok(());
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(Error::Input(e)),
        }
    }
}

/// Deliver one record including its terminator when present. Only a record
/// crossing a block boundary needs scratch storage.
pub fn records(
    a: &Alloc,
    input: &mut dyn Read,
    sep: u8,
    mut accept: impl FnMut(&[u8]) -> Work<bool>,
) -> Work {
    let mut held = Vec::new();
    let mut stopped = false;
    chunks(input, |block| {
        for part in block.split_inclusive(|&b| b == sep) {
            let complete = part.last() == Some(&sep);
            let line = if complete && held.is_empty() {
                part
            } else {
                allocation::extend_from_slice_in(a, &mut held, part)?;
                if !complete {
                    continue;
                }
                &held
            };
            if !accept(line)? {
                stopped = true;
                return Ok(false);
            }
            held.clear();
        }
        Ok(true)
    })?;
    if !stopped && !held.is_empty() {
        accept(&held)?;
    }
    Ok(())
}

pub fn size(s: &str) -> Work<usize> {
    let split = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    let (value, scale) = s.split_at(split);
    let scale = match scale {
        "" | "c" | "B" => 1,
        "w" => 2,
        "b" => 512,
        "K" | "k" | "KiB" => 1024,
        "M" | "MiB" => 1 << 20,
        "G" | "GiB" => 1 << 30,
        "kB" | "KB" => 1000,
        "MB" => 1_000_000,
        "GB" => 1_000_000_000,
        _ => return Err(Error::Usage("invalid size suffix")),
    };
    value
        .parse::<usize>()
        .ok()
        .and_then(|n| n.checked_mul(scale))
        .ok_or(Error::Usage("invalid size"))
}

pub fn info(args: &[OsString], name: &str, usage: &str) -> Option<Status> {
    let [arg] = args else { return None };
    if arg == "--help" {
        Some(run(name, |out| {
            let space = if usage.is_empty() { "" } else { " " };
            writeln!(out, "Usage: {name}{space}{usage}")?;
            Ok(0)
        }))
    } else if arg == "--version" {
        Some(run(name, |out| {
            writeln!(out, "{name} (td-util) 0.1.0")?;
            Ok(0)
        }))
    } else {
        None
    }
}

#[test]
fn tee_reserves_targets_before_reading() {
    let args = [OsString::from("/dev/null")];
    let mut input = b"copy".as_slice();
    assert_eq!(
        tee_stream(&Alloc::new(0), &args, &mut input, &mut io::sink()),
        Ok(1)
    );
    assert_eq!(input, b"copy");
    assert_eq!(
        tee_stream(&Alloc::new(1), &args, &mut input, &mut io::sink()),
        Ok(0)
    );
    assert!(input.is_empty());
    let unlimited = Alloc::UNLIMITED;
    assert_eq!(
        tee_stream(&unlimited, &args, &mut b"again".as_slice(), &mut io::sink()),
        Ok(0)
    );
}

#[test]
#[allow(clippy::unwrap_used)]
fn tee_stops_reading_when_the_last_output_closes() {
    let (reader, mut writer) = io::pipe().unwrap();
    drop(reader);
    let mut input = io::repeat(1).take(100_000);
    let unlimited = Alloc::UNLIMITED;
    assert_eq!(tee_stream(&unlimited, &[], &mut input, &mut writer), Ok(0));
    assert!(input.limit() > 0);
}

pub fn tee(a: &Alloc, args: &[OsString]) -> Status {
    if let Some(info) = info(args, "tee", "[-a|--append] [FILE...]") {
        return info;
    }
    tee_stream(a, args, &mut io::stdin().lock(), &mut io::stdout().lock())
}

fn tee_stream(
    a: &Alloc,
    mut args: &[OsString],
    input: &mut dyn Read,
    out: &mut dyn Write,
) -> Status {
    report("tee", || {
        let mut append = false;
        while let Some((arg, rest)) = args.split_first() {
            if arg == "-a" || arg == "--append" {
                append = true;
                args = rest;
            } else if arg == "--" {
                args = rest;
                break;
            } else if arg.as_bytes().starts_with(b"-") && arg != "-" {
                return Err(Error::Usage("usage: tee [-a] [FILE...]"));
            } else {
                break;
            }
        }
        let mut targets = allocation::with_capacity_in(a, args.len())?;
        let mut status = 0;
        let mut options = OpenOptions::new();
        options.create(true).write(true).truncate(!append);
        OpenOptions::append(&mut options, append);
        for path in args {
            match options.open(path) {
                Ok(f) => allocation::push_in(a, &mut targets, (path, f))?,
                Err(e) => {
                    let _ = writeln!(io::stderr().lock(), "tee: {}: {e}", path.display());
                    status = 1;
                }
            }
        }
        let mut write_stdout = true;
        chunks(input, |bytes| {
            if write_stdout {
                // A prompt without a newline must reach its reader before the next read.
                if let Err(e) = out.write_all(bytes).and_then(|()| out.flush()) {
                    write_stdout = false;
                    if e.kind() != io::ErrorKind::BrokenPipe {
                        let _ = writeln!(io::stderr().lock(), "tee: standard output: {e}");
                        status = 1;
                    }
                }
            }
            targets.retain_mut(|(path, f)| match f.write_all(bytes) {
                Ok(()) => true,
                Err(e) => {
                    let _ = writeln!(io::stderr().lock(), "tee: {}: {e}", path.display());
                    status = 1;
                    false
                }
            });
            Ok(write_stdout || !targets.is_empty())
        })?;
        Ok(status)
    })
}

/// Decode a tr escape, consuming the longest octal prefix that fits a byte.
pub fn escape(bytes: &mut &[u8]) -> Option<u8> {
    let (&first, rest) = bytes.split_first()?;
    *bytes = rest;
    let mut value = match first {
        b'0'..=b'7' => first - b'0',
        b'a' => return Some(7),
        b'b' => return Some(8),
        b'f' => return Some(12),
        b'n' => return Some(b'\n'),
        b'r' => return Some(b'\r'),
        b't' => return Some(b'\t'),
        b'v' => return Some(11),
        c => return Some(c),
    };
    for _ in 0..2 {
        let Some((&digit @ b'0'..=b'7', rest)) = bytes.split_first() else {
            break;
        };
        let Some(shifted) = value.checked_mul(8) else {
            break;
        };
        value = shifted + (digit - b'0');
        *bytes = rest;
    }
    Some(value)
}

pub fn no_options(args: &[OsString]) -> &[OsString] {
    match args {
        [sep, rest @ ..] if sep == "--" => rest,
        _ => args,
    }
}

pub fn echo(_: &Alloc, mut args: &[OsString]) -> Status {
    run("echo", |out| {
        let (mut newline, mut escapes) = (true, false);
        while let Some((arg, rest)) = args.split_first() {
            let Some(flags) = arg.as_bytes().strip_prefix(b"-") else {
                break;
            };
            if flags.is_empty() || !flags.iter().all(|b| b"neE".contains(b)) {
                break;
            }
            for flag in flags {
                match flag {
                    b'n' => newline = false,
                    b'e' => escapes = true,
                    _ => escapes = false,
                }
            }
            args = rest;
        }
        for (i, arg) in args.iter().enumerate() {
            if i > 0 {
                out.write_all(b" ")?
            }
            let mut bytes = arg.as_bytes();
            while let Some((&b, rest)) = bytes.split_first() {
                bytes = rest;
                if escapes && b == b'\\' {
                    match crate::model_printf::escape(&mut bytes, true) {
                        Ok(None) => return Ok(0),
                        Ok(Some(c)) => out.write_all(&[c])?,
                        Err(crate::model_printf::Error::Unsupported(c)) => {
                            out.write_all(&[b'\\', c])?
                        }
                        Err(_) => out.write_all(br"\x")?,
                    }
                    continue;
                }
                out.write_all(&[b])?;
            }
        }
        if newline {
            out.write_all(b"\n")?;
        }
        Ok(0)
    })
}
