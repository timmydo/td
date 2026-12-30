//! Shared streaming I/O for byte-oriented commands.
use crate::allocation::{self, Alloc};
use std::ffi::{OsStr, OsString};
use std::fs::File;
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
    match op(&mut out).and_then(|status| {
        out.flush()?;
        Ok(status)
    }) {
        Ok(code) => Ok(code),
        Err(Error::Io(e)) if e.kind() == io::ErrorKind::BrokenPipe => Ok(0),
        Err(e) => {
            let _ = writeln!(io::stderr().lock(), "{name}: {e}");
            Ok(1)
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
    if paths.is_empty() {
        use_input(OsStr::new("-"), &mut io::stdin().lock())?;
    }
    let mut status = 0;
    for path in paths {
        if path == "-" {
            use_input(path, &mut io::stdin().lock())?;
        } else {
            match File::open(path) {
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
            writeln!(out, "Usage: {name} {usage}")?;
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
