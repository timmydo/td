//! Incremental counts, prefix and suffix selection.
use crate::allocation::{self, Alloc};
use crate::text::{self, Error::Usage, Status, Work};
use std::collections::VecDeque;
use std::ffi::OsString;
use std::io::{Read, Write};
use std::os::unix::ffi::OsStrExt;

#[derive(Default)]
struct Selection {
    bytes: bool,
    count: usize,
    from_start: bool,
    exclude: bool,
    zero: bool,
}

fn stream(input: &mut dyn Read, out: &mut dyn Write, opt: &Selection) -> Work<usize> {
    let mut left = opt.count;
    if left == 0 && !opt.exclude {
        return Ok(0);
    }
    if opt.bytes && !opt.exclude {
        text::chunks(&mut input.take(left as u64), |block| {
            out.write_all(block)?;
            Ok(true)
        })?;
        return Ok(0);
    }
    let mut unread = 0;
    let separator = if opt.zero { 0 } else { b'\n' };
    text::chunks(input, |block| {
        let mut take = 0;
        if opt.bytes {
            take = left.min(block.len());
            left -= take;
        } else {
            while left != 0 {
                let Some(&b) = block.get(take) else { break };
                take += 1;
                if b == separator {
                    left -= 1
                }
            }
        }
        let data = if opt.exclude {
            block.get(take..)
        } else {
            block.get(..take)
        };
        out.write_all(data.unwrap_or_default())?;
        if !opt.exclude && left == 0 {
            unread = block.len() - take;
        }
        Ok(opt.exclude || left > 0)
    })?;
    Ok(unread)
}

fn select(
    a: &Alloc,
    stdin: bool,
    input: &mut dyn Read,
    out: &mut dyn Write,
    opt: &Selection,
) -> Work {
    if opt.from_start {
        if !stdin || opt.exclude {
            return stream(input, out, opt).map(|_| ());
        }
        use std::io::{self, Seek, SeekFrom};
        use std::os::fd::AsFd;
        // A buffered stdin could keep bytes beyond a byte limit. Read the
        // shared file description directly and return any extra line bytes.
        let fd = io::stdin()
            .as_fd()
            .try_clone_to_owned()
            .map_err(text::Error::Input)?;
        let mut file = std::fs::File::from(fd);
        let unread = stream(&mut file, out, opt)?;
        if unread != 0 {
            if let Err(e) = file.seek(SeekFrom::Current(-(unread as i64))) {
                if e.kind() != io::ErrorKind::NotSeekable {
                    return Err(text::Error::Input(e));
                }
            }
        }
        return Ok(());
    }
    let n = opt.count;
    if n == 0 {
        return if opt.exclude {
            text::chunks(input, |block| {
                out.write_all(block)?;
                Ok(true)
            })
        } else {
            Ok(())
        };
    }
    if opt.bytes {
        let mut pending = VecDeque::new();
        text::chunks(input, |block| {
            for &b in block {
                if pending.len() == n {
                    if let Some(old) = pending.pop_front() {
                        if opt.exclude {
                            out.write_all(&[old])?;
                        }
                    }
                }
                allocation::push_back(a, &mut pending, b)?;
            }
            Ok(true)
        })?;
        if !opt.exclude {
            let (first, last) = pending.as_slices();
            out.write_all(first)?;
            out.write_all(last)?;
        }
    } else {
        let mut lines: VecDeque<Vec<u8>> = VecDeque::new();
        text::records(a, input, if opt.zero { 0 } else { b'\n' }, |record| {
            let mut line = if lines.len() == n {
                lines.pop_front().unwrap_or_default()
            } else {
                Vec::new()
            };
            if opt.exclude {
                out.write_all(&line)?;
            }
            line.clear();
            allocation::extend_from_slice_in(a, &mut line, record)?;
            allocation::push_back(a, &mut lines, line)?;
            Ok(true)
        })?;
        if !opt.exclude {
            for line in lines {
                out.write_all(&line)?;
            }
        }
    }
    Ok(())
}

fn section(a: &Alloc, mut args: &[OsString], head: bool) -> Status {
    let name = if head { "head" } else { "tail" };
    if let Some(info) = text::info(args, name, "[-qvz] [-n COUNT | -c COUNT] [FILE...]") {
        return info;
    }
    text::run(name, |out| {
        let mut opt = Selection {
            count: 10,
            from_start: head,
            ..Selection::default()
        };
        let mut headers = None;
        while let Some((arg, rest)) = args.split_first() {
            if arg == "-" || !arg.as_bytes().starts_with(b"-") {
                break;
            }
            let s = text::plain(arg)?;
            args = rest;
            let value = match s {
                "--" => break,
                "--quiet" | "--silent" => {
                    headers = Some(false);
                    continue;
                }
                "--verbose" => {
                    headers = Some(true);
                    continue;
                }
                "--zero-terminated" => {
                    opt.zero = true;
                    continue;
                }
                "--lines" | "--bytes" => {
                    opt.bytes = s == "--bytes";
                    None
                }
                _ if s.starts_with("--lines=") || s.starts_with("--bytes=") => {
                    let (flag, count) = s.split_once('=').ok_or(Usage("missing count"))?;
                    opt.bytes = flag == "--bytes";
                    Some(count)
                }
                _ => {
                    let flags = s.strip_prefix('-').ok_or(Usage("expected option"))?;
                    if flags.starts_with(|c: char| c.is_ascii_digit()) {
                        opt.bytes = !flags.bytes().all(|b| b.is_ascii_digit());
                        Some(flags)
                    } else {
                        let mut flags = flags.chars();
                        let mut count = false;
                        for flag in flags.by_ref() {
                            match flag {
                                'q' => headers = Some(false),
                                'v' => headers = Some(true),
                                'z' => opt.zero = true,
                                'n' | 'c' => {
                                    opt.bytes = flag == 'c';
                                    count = true;
                                    break;
                                }
                                _ => {
                                    return Err(Usage(
                                        "expected [-qvz] [-n COUNT | -c COUNT] [FILE...]",
                                    ))
                                }
                            }
                        }
                        if !count {
                            continue;
                        }
                        (!flags.as_str().is_empty()).then_some(flags.as_str())
                    }
                }
            };
            let number = match value {
                Some("") => return Err(Usage("missing count")),
                Some(s) => s,
                None => {
                    let (next, rest) = args.split_first().ok_or(Usage("missing count"))?;
                    args = rest;
                    text::plain(next)?
                }
            };
            opt.exclude = if head {
                number.starts_with('-')
            } else {
                number.starts_with('+')
            };
            opt.from_start = head != opt.exclude;
            let unsigned = number.strip_prefix(['-', '+']).unwrap_or(number);
            opt.count = text::size(unsigned)?;
            if !head && opt.exclude {
                opt.count = opt.count.saturating_sub(1)
            }
        }
        let mut first = true;
        let mut failed = false;
        let status = text::files(name, args, |path, input| {
            if headers.unwrap_or(args.len() > 1) {
                if !first {
                    out.write_all(b"\n")?;
                }
                out.write_all(b"==> ")?;
                out.write_all(if path == "-" {
                    b"standard input"
                } else {
                    path.as_bytes()
                })?;
                out.write_all(b" <==\n")?;
                first = false;
            }
            let stdin = path == "-";
            match select(a, stdin, input, out, &opt) {
                Err(text::Error::Input(error)) => {
                    let _ = writeln!(
                        std::io::stderr().lock(),
                        "{name}: {}: {error}",
                        path.display()
                    );
                    failed = true;
                    Ok(())
                }
                other => other,
            }
        })?;
        Ok(if failed { 1 } else { status })
    })
}

#[cfg(test)]
mod head_tests {
    #![allow(clippy::panic)]
    use super::*;

    #[test]
    fn a_record_crossing_a_block_propagates_each_reservation_failure() {
        let mut data = vec![b'a'; 32769];
        data.extend_from_slice(b"\nb\n");
        for bytes in [false, true] {
            let opt = Selection {
                bytes,
                count: 1,
                exclude: true,
                ..Selection::default()
            };
            let mut passed = false;
            for limit in 0..32 {
                let mut out = Vec::new();
                match select(
                    &Alloc::new(limit),
                    false,
                    &mut data.as_slice(),
                    &mut out,
                    &opt,
                ) {
                    Err(text::Error::Memory) => (),
                    Ok(()) => {
                        assert!(limit > 0);
                        assert_eq!(
                            out,
                            data.get(..data.len() - if bytes { 1 } else { 2 })
                                .unwrap_or_default()
                        );
                        passed = true;
                        break;
                    }
                    other => panic!("{other:?}"),
                }
            }
            assert!(passed);
        }
    }
}

pub fn head(a: &Alloc, args: &[OsString]) -> Status {
    section(a, args, true)
}

pub fn tail(a: &Alloc, args: &[OsString]) -> Status {
    section(a, args, false)
}
