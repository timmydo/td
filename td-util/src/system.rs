//! System commands.
use crate::allocation::Alloc;
use crate::fileops::Status;
use crate::sys;
use std::ffi::OsString;
use std::io::{self, IsTerminal, Write};
use std::os::unix::ffi::OsStrExt;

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
