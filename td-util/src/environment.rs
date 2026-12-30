//! Environment utilities preserve non-UTF-8 variables and command arguments.
use crate::allocation::Alloc;
use std::ffi::{OsStr, OsString};
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::process::Command;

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

fn output(
    applet: &str,
    failure: u8,
    run: impl FnOnce(&mut io::StdoutLock<'_>) -> io::Result<u8>,
) -> u8 {
    let mut out = io::stdout().lock();
    let result = run(&mut out).and_then(|code| out.flush().map(|()| code));
    match result {
        Ok(code) => code,
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => 0,
        Err(e) => {
            let _ = writeln!(io::stderr().lock(), "{applet}: {e}");
            failure
        }
    }
}

pub fn printenv(_: &Alloc, args: &[OsString]) -> Result<u8, String> {
    Ok(output("printenv", 2, |out| write_printenv(out, args)))
}

pub fn env(a: &Alloc, args: &[OsString]) -> Result<u8, String> {
    Ok(match run_env(a, args) {
        Ok(code) => code,
        Err(msg) => {
            let _ = writeln!(io::stderr().lock(), "env: {msg}");
            125
        }
    })
}

fn run_env(a: &Alloc, mut args: &[OsString]) -> Result<u8, &'static str> {
    let mut clear = false;
    let mut zero = false;
    let mut directory = None;
    let mut changes = Vec::new();
    let usage = || "usage: env [-i0] [-u NAME] [-C DIR] [NAME=VALUE...] [COMMAND [ARG...]]";
    while let Some((arg, rest)) = args.split_first() {
        let flag = arg.as_bytes();
        if !flag.starts_with(b"-") {
            break;
        }
        args = rest;
        match flag {
            b"--help" | b"-h" => {
                return Ok(output("env", 125, |out| {
                    out.write_all(b"Usage: env [-i] [-0] [-u NAME] [-C DIR] [NAME=VALUE...] [COMMAND [ARG...]]\n")?;
                    Ok(0)
                }));
            }
            b"--version" | b"-V" => {
                return Ok(output("env", 125, |out| {
                    out.write_all(b"env (td-util) 0.1.0\n")?;
                    Ok(0)
                }));
            }
            b"-i0" | b"-0i" => {
                clear = true;
                zero = true
            }
            _ if flag.starts_with(b"--unset=") || flag.starts_with(b"-u") && flag.len() > 2 => {
                let raw = flag
                    .strip_prefix(b"--unset=")
                    .or_else(|| flag.strip_prefix(b"-u"))
                    .ok_or_else(usage)?;
                if raw.is_empty() || raw.contains(&b'=') {
                    return Err(usage());
                }
                crate::allocation::push_in(a, &mut changes, (OsStr::from_bytes(raw), None))
                    .map_err(|_| "out of memory")?;
            }
            _ if flag.starts_with(b"--chdir=") || flag.starts_with(b"-C") && flag.len() > 2 => {
                let raw = flag
                    .strip_prefix(b"--chdir=")
                    .or_else(|| flag.strip_prefix(b"-C"))
                    .ok_or_else(usage)?;
                directory = Some(OsStr::from_bytes(raw));
            }
            b"--" => break,
            b"-" | b"-i" | b"--ignore-environment" => clear = true,
            b"-0" | b"--null" => zero = true,
            b"-C" | b"--chdir" | b"-u" | b"--unset" => {
                let (val, rest) = args.split_first().ok_or_else(usage)?;
                args = rest;
                if flag == b"-C" || flag == b"--chdir" {
                    directory = Some(val.as_os_str());
                } else {
                    if val.is_empty() || val.as_bytes().contains(&b'=') {
                        return Err(usage());
                    }
                    crate::allocation::push_in(a, &mut changes, (val.as_os_str(), None))
                        .map_err(|_| "out of memory")?;
                }
            }
            _ => return Err(usage()),
        }
    }
    while let Some((arg, rest)) = args.split_first() {
        let Some(eq) = arg.as_bytes().iter().position(|&b| b == b'=') else {
            break;
        };
        let (name, value) = arg.as_bytes().split_at(eq);
        if name.is_empty() {
            return Err(usage());
        }
        crate::allocation::push_in(
            a,
            &mut changes,
            (
                OsStr::from_bytes(name),
                Some(OsStr::from_bytes(value.get(1..).ok_or_else(usage)?)),
            ),
        )
        .map_err(|_| "out of memory")?;
        args = rest;
    }
    if let Some((cmd, rest)) = args.split_first() {
        if zero {
            return Err(usage());
        }
        let mut command = Command::new(cmd);
        if clear {
            command.env_clear();
        }
        if let Some(dir) = directory {
            if let Err(err) = std::env::set_current_dir(dir) {
                let _ = writeln!(io::stderr().lock(), "env: {}: {err}", dir.display());
                return Ok(125);
            }
        }
        for (key, value) in changes {
            if let Some(value) = value {
                command.env(key, value);
            } else {
                command.env_remove(key);
            }
        }
        let err = command.args(rest).exec();
        let _ = writeln!(io::stderr().lock(), "env: {}: {err}", cmd.display());
        return Ok(if err.kind() == std::io::ErrorKind::NotFound {
            127
        } else {
            126
        });
    }
    if directory.is_some() {
        return Err(usage());
    }
    Ok(output("env", 125, |out| {
        if !clear {
            for (name, value) in std::env::vars_os() {
                if !changes.iter().any(|(key, _)| *key == name) {
                    print(out, Some(&name), &value, zero)?;
                }
            }
        }
        let mut remaining = changes.as_slice();
        while let Some(((key, value), rest)) = remaining.split_first() {
            if let Some(value) = value {
                if !rest.iter().any(|(other, _)| other == key) {
                    print(out, Some(key), value, zero)?;
                }
            }
            remaining = rest;
        }
        Ok(0)
    }))
}
