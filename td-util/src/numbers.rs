use crate::allocation::Alloc;
use crate::text::{self, Error::Usage, Status, Work};
use std::ffi::OsString;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
fn integer(s: &str) -> Work<i128> {
    s.parse().map_err(|_| Usage("expected an integer"))
}

fn sequence(mut args: &[OsString], out: &mut dyn Write) -> Work {
    let mut sep = &b"\n"[..];
    let mut pad = false;
    while let Some((arg, rest)) = args.split_first() {
        let raw = arg.as_bytes();
        if arg == "--" || !raw.starts_with(b"-") || matches!(raw.get(1), Some(b'0'..=b'9' | b'.')) {
            break;
        }
        args = rest;
        if arg == "--equal-width" {
            pad = true;
            continue;
        }
        if let Some(s) = raw.strip_prefix(b"--separator=") {
            sep = s;
            continue;
        }
        let mut flags = if arg == "--separator" {
            b"s".as_slice()
        } else {
            raw.strip_prefix(b"-")
                .filter(|s| !s.is_empty())
                .ok_or(Usage("missing option"))?
        };
        while let Some((&flag, tail)) = flags.split_first() {
            match flag {
                b'w' => pad = true,
                b's' => {
                    sep = if tail.is_empty() {
                        let (s, remaining) =
                            args.split_first().ok_or(Usage("missing separator"))?;
                        args = remaining;
                        s.as_bytes()
                    } else {
                        tail
                    };
                    break;
                }
                _ => return Err(Usage("unknown option")),
            }
            flags = tail;
        }
    }
    let (from, inc, to) = match text::no_options(args) {
        [last] => ("1", "1", text::plain(last)?),
        [first, last] => (text::plain(first)?, "1", text::plain(last)?),
        [first, step, last] => (text::plain(first)?, text::plain(step)?, text::plain(last)?),
        _ => return Err(Usage("usage: seq [-w] [-s SEP] [FIRST [STEP]] LAST")),
    };
    let precision = |s: &str| s.split_once('.').map_or(0, |(_, r)| r.len());
    let printed = precision(from).max(precision(inc));
    let decimals = printed.max(precision(to));
    let scale = 10i128
        .checked_pow(decimals as u32)
        .ok_or(Usage("too many digits"))?;
    let parse = |s: &str| -> Work<i128> {
        let (whole, frac) = s.split_once('.').unwrap_or((s, ""));
        let whole = if matches!(whole, "-" | "+" | "") && !frac.is_empty() {
            0
        } else {
            integer(whole)?
        };
        let mut f = 0i128;
        for d in frac.bytes() {
            if !d.is_ascii_digit() {
                return Err(Usage("bad fraction"));
            }
            f = f * 10 + i128::from(d - b'0');
        }
        f *= 10i128.pow((decimals - frac.len()) as u32);
        whole
            .checked_mul(scale)
            .and_then(|n| n.checked_add(if s.starts_with('-') { -f } else { f }))
            .ok_or(Usage("number too large"))
    };
    let (mut n, step, last) = (parse(from)?, parse(inc)?, parse(to)?);
    if step == 0 {
        return Err(Usage("zero increment"));
    }
    let integer_width = |s: &str| {
        let whole = s.split_once('.').map_or(s, |(whole, _)| whole);
        whole.strip_prefix(['+', '-']).unwrap_or(whole).len().max(1)
            + usize::from(s.starts_with('-'))
    };
    let width = if pad {
        integer_width(from)
            .max(integer_width(inc))
            .max(integer_width(to))
    } else {
        0
    };
    let extra = 10u128.pow((decimals - printed) as u32);
    let mut first = true;
    while if step > 0 { n <= last } else { n >= last } {
        if !first {
            out.write_all(sep)?;
        }
        let negative = n < 0 || (first && n == 0 && from.starts_with('-'));
        first = false;
        if negative {
            out.write_all(b"-")?;
        }
        let columns = width.saturating_sub(usize::from(negative));
        let value = n.unsigned_abs();
        write!(out, "{:0columns$}", value / scale as u128)?;
        if printed != 0 {
            write!(out, ".{:0printed$}", (value % scale as u128) / extra)?;
        }
        let Some(next) = n.checked_add(step) else {
            break;
        };
        n = next;
    }
    if !first {
        out.write_all(b"\n")?;
    }
    Ok(())
}

pub fn seq(_: &Alloc, args: &[OsString]) -> Status {
    if let Some(info) = text::info(args, "seq", "[-w] [-s SEP] [FIRST [STEP]] LAST") {
        return info;
    }
    text::run("seq", |out| {
        sequence(args, out)?;
        Ok(0)
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    #[test]
    fn fractional_steps_do_not_drift() {
        let mut out = Vec::new();
        sequence(&["-0.2".into(), "0.1".into(), "0.1".into()], &mut out).unwrap();
        assert_eq!(out, b"-0.2\n-0.1\n0.0\n0.1\n");
    }
}
