//! Split Unix names lexically, including names which are not valid UTF-8.
use crate::allocation::{self, Alloc};
use std::ffi::OsString;
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;

fn invalid(a: &Alloc, msg: impl std::fmt::Display) -> String {
    allocation::format_in(a, format_args!("{msg}")).unwrap_or_default()
}

pub(super) fn strip_slashes(raw: &[u8]) -> &[u8] {
    if let Some(last) = raw.iter().rposition(|b| *b != b'/') {
        raw.get(..=last).unwrap_or(raw)
    } else if raw.is_empty() {
        raw
    } else {
        b"/"
    }
}

fn print(out: &mut impl Write, bytes: &[u8], zero: bool) -> io::Result<()> {
    out.write_all(bytes)?;
    out.write_all(if zero { b"\0" } else { b"\n" })
}

fn print_names<'a>(
    a: &Alloc,
    names: impl IntoIterator<Item = &'a OsString>,
    zero: bool,
    part: impl Fn(&[u8]) -> &[u8],
) -> Result<u8, String> {
    let mut out = io::stdout().lock();
    let result = names
        .into_iter()
        .try_for_each(|name| print(&mut out, part(strip_slashes(name.as_bytes())), zero))
        .and_then(|()| out.flush());
    match result {
        Ok(()) => Ok(0),
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(0),
        Err(e) => Err(invalid(a, e)),
    }
}

pub fn basename(a: &Alloc, args: &[OsString]) -> Result<u8, String> {
    const HELP: &str = concat!(
        "Usage: basename [-az] [-s SUFFIX] NAME... or basename NAME [SUFFIX]\n",
        "  -a, --multiple  process multiple names\n",
        "  -s, --suffix    remove a suffix and imply -a\n",
        "  -z, --zero      terminate names with NUL\n",
    );
    let mut zero = false;
    let mut multiple = false;
    let mut suffix = None;
    let mut args = args.iter();
    // A positional suffix can start with a dash, even a valid option.
    while let Some(arg) = args.as_slice().first() {
        let bytes = arg.as_bytes();
        if !bytes.starts_with(b"-") || bytes == b"-" {
            break;
        }
        args.next();
        match bytes {
            b"-h" | b"--help" => {
                crate::emit(HELP)?;
                return Ok(0);
            }
            b"-V" | b"--version" => {
                crate::emit("basename (td-util) 0.1.0\n")?;
                return Ok(0);
            }
            b"--" => break,
            b"--zero" => zero = true,
            b"--multiple" => multiple = true,
            b"--suffix" => {
                suffix = Some(
                    args.next()
                        .ok_or_else(|| invalid(a, "missing suffix"))?
                        .as_bytes(),
                )
            }
            v if v.starts_with(b"--suffix=") => suffix = v.get(9..),
            _ => {
                let mut short = bytes.get(1..).unwrap_or_default();
                while let Some((&flag, rest)) = short.split_first() {
                    match flag {
                        b'z' => zero = true,
                        b'a' => multiple = true,
                        b's' => {
                            suffix = Some(if rest.is_empty() {
                                args.next()
                                    .ok_or_else(|| invalid(a, "missing suffix"))?
                                    .as_bytes()
                            } else {
                                rest
                            });
                            break;
                        }
                        _ => return Err(invalid(a, HELP.trim_end())),
                    }
                    short = rest;
                }
            }
        }
    }
    let names = match args.as_slice() {
        [] => return Err(invalid(a, HELP.trim_end())),
        names if multiple || suffix.is_some() || names.len() == 1 => names,
        [name, ending] => {
            suffix = Some(ending.as_bytes());
            std::slice::from_ref(name)
        }
        _ => return Err(invalid(a, HELP.trim_end())),
    };
    print_names(a, names, zero, |raw| {
        let last = if raw == b"/" {
            raw
        } else {
            raw.rsplit(|b| *b == b'/').next().unwrap_or_default()
        };
        match suffix {
            Some(s) if s.len() < last.len() => last.strip_suffix(s).unwrap_or(last),
            _ => last,
        }
    })
}

pub fn dirname(a: &Alloc, args: &[OsString]) -> Result<u8, String> {
    const HELP: &str = "Usage: dirname [-z|--zero] NAME...\n\
        Print each directory prefix, terminating with NUL for -z.\n";

    // An option before -- governs even the names to its left.
    let mut groups = args.splitn(2, |arg| arg == "--");
    let mixed = groups.next().unwrap_or_default();
    let literal = groups.next().unwrap_or_default();
    let option = |arg: &OsString| arg.as_bytes().starts_with(b"-") && arg != "-";
    let mut zero = false;
    for arg in mixed.iter().filter(|arg| option(arg)) {
        let bytes = arg.as_bytes();
        let flags = if b"--zero".starts_with(bytes) {
            b"z".as_slice()
        } else if b"--version".starts_with(bytes) {
            b"V"
        } else if b"--help".starts_with(bytes) {
            b"h"
        } else {
            bytes.get(1..).unwrap_or_default()
        };
        for flag in flags {
            match flag {
                b'z' => zero = true,
                b'V' => {
                    crate::emit("dirname (td-util) 0.1.0\n")?;
                    return Ok(0);
                }
                b'h' => {
                    crate::emit(HELP)?;
                    return Ok(0);
                }
                _ => return Err(invalid(a, HELP.trim_end())),
            }
        }
    }
    let mut names = mixed
        .iter()
        .filter(|arg| !option(arg))
        .chain(literal)
        .peekable();
    if names.peek().is_none() {
        return Err(invalid(a, HELP.trim_end()));
    }
    print_names(a, names, zero, |raw| {
        match raw.iter().rposition(|b| *b == b'/') {
            None => b".".as_slice(),
            Some(0) => b"/",
            Some(i) => strip_slashes(raw.get(..i).unwrap_or_default()),
        }
    })
}

pub fn pwd(a: &Alloc, args: &[OsString]) -> Result<u8, String> {
    const HELP: &str =
        "Usage: pwd [-LP]\nPrint the physical directory (-P) or verified logical path (-L).\n";
    let mut logical = false;
    let mut end = false;
    for arg in args {
        let bytes = arg.as_bytes();
        match bytes {
            _ if end => return Err(invalid(a, HELP)),
            b"--" => end = true,
            b"-h" | b"--help" => {
                crate::emit(HELP)?;
                return Ok(0);
            }
            b"-V" | b"--version" => {
                crate::emit("pwd (td-util) 0.1.0\n")?;
                return Ok(0);
            }
            b"--logical" => logical = true,
            b"--physical" => logical = false,
            [b'-', rest @ ..] if !rest.is_empty() => {
                for flag in rest {
                    logical = match flag {
                        b'P' => false,
                        b'L' => true,
                        _ => return Err(invalid(a, HELP)),
                    }
                }
            }
            _ => return Err(invalid(a, HELP)),
        }
    }
    let current = std::env::current_dir().map_err(|e| invalid(a, e))?;
    let pwd = logical
        .then(|| std::env::var_os("PWD"))
        .flatten()
        .filter(|value| {
            let path = std::path::Path::new(value);
            path.is_absolute()
                && !value
                    .as_bytes()
                    .split(|&b| b == b'/')
                    .any(|s| matches!(s, b"." | b".."))
                && path.canonicalize().is_ok_and(|p| p == current)
        });
    let name = pwd.as_deref().unwrap_or_else(|| current.as_os_str());
    let mut out = io::stdout().lock();
    print(&mut out, name.as_bytes(), false)
        .and_then(|_| out.flush())
        .map_err(|e| invalid(a, e))?;
    Ok(0)
}
