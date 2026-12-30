//! Record filters. Comparison, field positions and character classes use the
//! C locale, including for records that are not UTF-8.
use crate::allocation::{self, Alloc};
use crate::text::{self, Error::Usage, Status, Work};
use std::ffi::OsString;
use std::fs::File;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;

fn option<'a>(args: &mut &'a [OsString]) -> Option<&'a [u8]> {
    let (arg, rest) = args.split_first()?;
    if arg == "--" {
        *args = rest;
        return None;
    }
    let flags = arg
        .as_bytes()
        .strip_prefix(b"-")
        .filter(|s| !s.is_empty())?;
    *args = rest;
    Some(flags)
}

fn line_end(data: &[u8], sep: u8) -> &[u8] {
    data.strip_suffix(&[sep]).unwrap_or(data)
}

#[cfg(test)]
mod uniq_tests {
    use super::*;
    #[test]
    #[allow(clippy::unwrap_used)]
    fn uniq_reports_failed_record_reservation() {
        let dir = td_fs::TempDir::new("td-util-uniq-reservation").unwrap();
        let input = dir.join("input");
        std::fs::write(&input, b"first\nfirst\n").unwrap();
        let args = [input.into_os_string(), dir.join("out").into_os_string()];
        assert_eq!(uniq(&Alloc::new(0), &args), Ok(1));
        assert_eq!(uniq(&Alloc::new(1), &args), Ok(0));
        let unlimited = Alloc::UNLIMITED;
        assert_eq!(uniq(&unlimited, &args), Ok(0));
        assert_eq!(std::fs::read(dir.join("out")).unwrap(), b"first\n");
    }
}

pub fn uniq(a: &Alloc, mut args: &[OsString]) -> Status {
    if let Some(info) = text::info(args, "uniq", "[-cdiuz] [INPUT [OUTPUT]]") {
        return info;
    }
    text::run("uniq", |out| {
        let (mut count, mut repeated, mut single, mut ignore_case) = (false, false, false, false);
        let mut sep = b'\n';
        while let Some(flags) = option(&mut args) {
            for flag in flags {
                match flag {
                    b'c' => count = true,
                    b'd' => repeated = true,
                    b'u' => single = true,
                    b'i' => ignore_case = true,
                    b'z' => sep = 0,
                    _ => return Err(Usage("usage: uniq [-cdiuz] [INPUT [OUTPUT]]")),
                }
            }
        }
        use std::os::fd::AsFd;
        use std::os::unix::fs::MetadataExt;

        let (input, output) = match args {
            [] => (None, None),
            [first] => (Some(first), None),
            [first, last] => (Some(first), Some(last)),
            _ => return Err(Usage("too many operands")),
        };
        let mut input = match input {
            Some(path) if path != "-" => match File::open(path) {
                Ok(file) => file,
                Err(e) => {
                    let _ = writeln!(std::io::stderr().lock(), "uniq: {}: {e}", path.display());
                    return Ok(1);
                }
            },
            _ => File::from(std::io::stdin().as_fd().try_clone_to_owned()?),
        };
        let mut file = if let Some(path) = output.filter(|p| *p != "-") {
            // Check the descriptors we actually use, including redirected stdin.
            let source = input.metadata()?;
            if source.is_dir() {
                return Err(Usage("input is a directory"));
            }
            let f = match File::options()
                .create(true)
                .write(true)
                .truncate(false)
                .open(path)
            {
                Ok(file) => file,
                Err(e) => {
                    let _ = writeln!(std::io::stderr().lock(), "uniq: {}: {e}", path.display());
                    return Ok(1);
                }
            };
            let target = f.metadata()?;
            if target.is_file() {
                if source.dev() == target.dev() && source.ino() == target.ino() {
                    return Err(Usage("input and output are the same file"));
                }
                f.set_len(0)?;
            }
            Some(f)
        } else {
            None
        };
        let out: &mut dyn Write = match &mut file {
            Some(f) => f,
            None => out,
        };
        let emit = |out: &mut dyn Write, line: &[u8], n: u64| -> Work {
            if n == 0 || (repeated && n == 1) || (single && n != 1) {
                return Ok(());
            }
            if count {
                write!(out, "{n:7} ")?;
            }
            out.write_all(line)?;
            out.write_all(&[sep])?;
            Ok(())
        };
        let mut previous: Vec<u8> = Vec::new();
        let mut n = 0;
        text::records(a, &mut input, sep, |record| {
            let line = line_end(record, sep);
            if n > 0
                && !(if ignore_case {
                    previous.eq_ignore_ascii_case(line)
                } else {
                    previous == line
                })
            {
                emit(out, &previous, n)?;
                n = 0;
            }
            if n == 0 {
                previous.clear();
                allocation::extend_from_slice_in(a, &mut previous, line)?;
            }
            n += 1;
            Ok(true)
        })?;
        emit(out, &previous, n)?;
        Ok(0)
    })
}
