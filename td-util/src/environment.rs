//! Environment utilities preserve non-UTF-8 variables and command arguments.
use crate::allocation::Alloc;
use std::ffi::{OsStr, OsString};
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;

fn print(out: &mut impl Write, key: Option<&OsStr>, value: &OsStr, zero: bool) -> io::Result<()> {
    if let Some(key) = key {
        out.write_all(key.as_bytes())?;
        out.write_all(b"=")?;
    }
    out.write_all(value.as_bytes())?;
    out.write_all(if zero { b"\0" } else { b"\n" })
}

fn write_printenv(out: &mut impl Write, mut args: &[OsString]) -> io::Result<u8> {
    let mut zero = false;
    while let Some((arg, rest)) = args.split_first() {
        match arg.as_bytes() {
            b"-h" | b"--help" => {
                out.write_all(b"Usage: printenv [-0|--null] [NAME...]\nPrint all variables or the values of named variables.\n")?;
                return Ok(0);
            }
            b"-V" | b"--version" => {
                out.write_all(b"printenv (td-util) 0.1.0\n")?;
                return Ok(0);
            }
            b"-0" | b"--null" => zero = true,
            b"--" => {
                args = rest;
                break;
            }
            b if b.starts_with(b"-") && b.len() > 1 => {
                crate::emit_err("printenv: usage: printenv [-0] [NAME...]\n");
                return Ok(2);
            }
            _ => break,
        }
        args = rest;
    }
    let mut code = 0;
    if args.is_empty() {
        for (key, value) in std::env::vars_os() {
            print(out, Some(&key), &value, zero)?;
        }
    }
    for key in args {
        // libc can match NAME=prefix against NAME=prefix=value.
        if key.as_bytes().contains(&b'=') {
            code = 1;
        } else if let Some(value) = std::env::var_os(key) {
            print(out, None, &value, zero)?;
        } else {
            code = 1;
        }
    }
    Ok(code)
}

pub fn printenv(_: &Alloc, args: &[OsString]) -> Result<u8, String> {
    let mut out = io::stdout().lock();
    let result = write_printenv(&mut out, args).and_then(|code| out.flush().map(|()| code));
    Ok(match result {
        Ok(code) => code,
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => 0,
        Err(e) => {
            let _ = writeln!(io::stderr().lock(), "printenv: {e}");
            2
        }
    })
}
