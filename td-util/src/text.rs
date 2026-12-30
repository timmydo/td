//! Shared streaming I/O for byte-oriented commands.
use crate::allocation::{self, Alloc};
use std::ffi::OsString;
use std::io::{self, Write};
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
