//! `reset` — make a terminal usable after a program left it otherwise.
//!
//! Two things hold a terminal's state and each needs its own repair: the
//! kernel's line settings (echo, line assembly, CR/NL mapping), and the
//! emulator's modes (alternate screen, hidden cursor, mouse reports, character
//! set, colours).
use std::fs::{File, OpenOptions};
use std::io::{self, IsTerminal, Write};
use std::os::fd::AsFd;
use std::os::unix::fs::OpenOptionsExt;

const USAGE: &str = "usage: reset\n\
    Restore the terminal's line settings and reset its display.\n";

/// CAN ends a control string the last program left open, which would swallow
/// what follows. RIS is the full reset: td-term and the kernel's console both
/// leave the alternate screen and drop every mode a program can set.
const SEQUENCE: &[u8] = b"\x18\x1bc";

/// Never take the terminal being repaired as this session's own.
const O_NOCTTY: i32 = 0o400;

fn open(path: &str) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(O_NOCTTY)
        .open(path)
}

/// The terminal to repair, and a handle to write to it through. Standard error
/// first, as ncurses' `reset` looks: it is the stream least often redirected.
fn terminal() -> io::Result<File> {
    let (err, out, input) = (io::stderr(), io::stdout(), io::stdin());
    let held = if err.is_terminal() {
        err.as_fd().try_clone_to_owned()?
    } else if out.is_terminal() {
        out.as_fd().try_clone_to_owned()?
    } else if input.is_terminal() {
        // `reset </dev/tty1` holds it read-only: open the same terminal again.
        // Without /proc the descriptor itself may still take the write.
        if let Ok(tty) = open("/proc/self/fd/0") {
            return Ok(tty);
        }
        input.as_fd().try_clone_to_owned()?
    } else {
        return open("/dev/tty");
    };
    Ok(File::from(held))
}

fn failed(what: &str, error: &io::Error) -> u8 {
    let _ = writeln!(io::stderr().lock(), "reset: {what}: {error}");
    1
}

pub fn run(mut args: std::env::ArgsOs) -> u8 {
    if let Some(arg) = args.next() {
        if arg == "--help" && args.next().is_none() {
            return u8::from(crate::emit(USAGE).is_err());
        }
        crate::emit_err(USAGE);
        return 2;
    }
    let mut tty = match terminal() {
        Ok(tty) => tty,
        Err(e) => return failed("no terminal", &e),
    };
    // Each repair is worth having without the other, so a refused line setting
    // does not keep the display from being reset, and is reported after it.
    let line = crate::term::sane(tty.as_fd());
    let display = tty.write_all(SEQUENCE);
    let mut status = 0;
    if let Err(e) = line {
        status = failed("line settings", &e);
    }
    if let Err(e) = display {
        status = failed("display", &e);
    }
    status
}
