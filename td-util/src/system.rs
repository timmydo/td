//! System commands.
use crate::allocation::Alloc;
use crate::fileops::Status;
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
