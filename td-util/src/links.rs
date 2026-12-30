//! Link management without path normalization or UTF-8 conversion.
use crate::allocation::{format_in, string_in, Alloc};
use std::ffi::OsString;
use std::os::unix::ffi::OsStrExt;

fn operands<'a>(
    a: &Alloc,
    args: &'a [OsString],
    usage: &str,
    version: &str,
) -> Result<Option<&'a [OsString]>, String> {
    match args {
        [arg] if arg == "--help" => crate::emit(usage)?,
        [arg] if arg == "--version" => crate::emit(version)?,
        [arg, rest @ ..] if arg == "--" => return Ok(Some(rest)),
        _ if args
            .iter()
            .any(|x| x != "-" && x.as_bytes().starts_with(b"-")) =>
        {
            return Err(string_in(a, usage.trim_end()).unwrap_or_default())
        }
        _ => return Ok(Some(args)),
    }
    Ok(None)
}

pub fn link(a: &Alloc, args: &[OsString]) -> Result<u8, String> {
    const USAGE: &str = "Usage: link FILE NEW\nCreate a hard link to FILE named NEW.\n";
    let Some(args) = operands(a, args, USAGE, "link (td-util) 0.1.0\n")? else {
        return Ok(0);
    };
    let [src, dest] = args else {
        return Err(string_in(a, USAGE.trim_end()).unwrap_or_default());
    };
    std::fs::hard_link(src, dest).map_err(|e| {
        format_in(
            a,
            format_args!("{} to {}: {e}", src.display(), dest.display()),
        )
        .unwrap_or_default()
    })?;
    Ok(0)
}

pub fn unlink(a: &Alloc, args: &[OsString]) -> Result<u8, String> {
    const USAGE: &str = "Usage: unlink FILE\nRemove a single directory entry.\n";
    let Some(args) = operands(a, args, USAGE, "unlink (td-util) 0.1.0\n")? else {
        return Ok(0);
    };
    let [path] = args else {
        return Err(string_in(a, USAGE.trim_end()).unwrap_or_default());
    };
    std::fs::remove_file(path)
        .map_err(|e| format_in(a, format_args!("{}: {e}", path.display())).unwrap_or_default())?;
    Ok(0)
}
