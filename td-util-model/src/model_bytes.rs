//! Byte comparison, octal dump formatting and xargs records.
use crate::allocation::format_into;
use crate::allocation::{self, push_in, Reservations};
use core::fmt;
use td_std::vec::Vec;

pub struct Difference {
    pub offset: usize,
    pub line: u64,
    pub left: u8,
    pub right: u8,
}
/// Count lines on the left only. Length mismatches are reported separately.
pub fn differences<'a>(left: &'a [u8], right: &'a [u8]) -> impl Iterator<Item = Difference> + 'a {
    let mut line = 1u64;
    left.iter()
        .zip(right)
        .enumerate()
        .filter_map(move |(i, (&x, &y))| {
            let diff = (x != y).then_some(Difference {
                offset: i + 1,
                line,
                left: x,
                right: y,
            });
            if x == b'\n' {
                line = line.saturating_add(1);
            }
            diff
        })
}

#[derive(Clone, Copy)]
pub enum Radix {
    None,
    Oct,
    Dec,
    Hex,
}

#[derive(Clone, Copy)]
pub enum Type {
    Hex,
    Oct,
    Unsigned,
    Signed,
}

struct Row<'a> {
    radix: Radix,
    addr: u64,
    ty: Type,
    bytes: &'a [u8],
}
impl fmt::Display for Row<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let addr = self.addr;
        match self.radix {
            Radix::None => Ok(()),
            Radix::Oct => write!(f, "{addr:07o}"),
            Radix::Dec => write!(f, "{addr:07}"),
            Radix::Hex => write!(f, "{addr:06x}"),
        }?;
        for &b in self.bytes {
            match self.ty {
                Type::Hex => write!(f, " {b:02x}"),
                Type::Oct => write!(f, " {b:03o}"),
                Type::Unsigned => write!(f, " {b:3}"),
                Type::Signed => write!(f, " {:4}", i8::from_ne_bytes([b])),
            }?;
        }
        f.write_str("\n")
    }
}

pub fn dump_row<'a>(
    out: &'a mut [u8],
    radix: Radix,
    addr: u64,
    ty: Type,
    bytes: &[u8],
) -> Result<&'a str, fmt::Error> {
    format_into(
        out,
        format_args!(
            "{}",
            Row {
                radix,
                addr,
                ty,
                bytes
            }
        ),
    )
}

/// Input records for xargs. Delimited input never interprets quotes.
#[derive(Clone, Copy)]
pub enum Split {
    Posix,
    Delim(u8),
}
#[derive(Debug, PartialEq, Eq)]
pub enum SplitError {
    Memory,
    Quote(u8),
}
impl From<allocation::Error> for SplitError {
    fn from(_: allocation::Error) -> Self {
        Self::Memory
    }
}

/// Finish parsing before the first invocation. A malformed final quote
/// must prevent even a complete earlier batch from running.
pub fn arguments(
    a: &impl Reservations,
    input: &[u8],
    how: Split,
    lines: bool,
    items: &mut Vec<Vec<u8>>,
) -> Result<(), SplitError> {
    let start = items.len();
    let result = match how {
        Split::Delim(d) => {
            let mut parts = input.split(|&b| b == d).peekable();
            let mut result = Ok(());
            while let Some(part) = parts.next() {
                if part.is_empty() && parts.peek().is_none() {
                    break;
                }
                if let Err(e) = allocation::copy_vec(a, part).and_then(|v| push_in(a, items, v)) {
                    result = Err(e.into());
                    break;
                }
            }
            result
        }
        Split::Posix if lines => input
            .split(|&b| b == b'\n')
            .try_for_each(|line| words(a, line, true, items)),
        Split::Posix => words(a, input, false, items),
    };
    if result.is_err() {
        items.truncate(start);
    }
    result
}

/// In replacement mode the caller has already split physical lines.
/// Keep blanks after the first token, including trailing blanks.
fn words(
    a: &impl Reservations,
    input: &[u8],
    line: bool,
    items: &mut Vec<Vec<u8>>,
) -> Result<(), SplitError> {
    let mut cur = Vec::new();
    let mut started = false;
    let mut quote = None;
    let mut bytes = input.iter().copied();
    while let Some(b) = bytes.next() {
        if let Some(q) = quote {
            match b {
                b'\n' => return Err(SplitError::Quote(q)),
                _ if b == q => quote = None,
                _ => push_in(a, &mut cur, b)?,
            }
            continue;
        }
        match b {
            b' ' | b'\t' | b'\n' if !line || !started => {
                if started {
                    push_in(a, items, core::mem::take(&mut cur))?;
                }
                started = false;
                continue;
            }
            b'\'' | b'"' => quote = Some(b),
            b'\\' => {
                if let Some(next) = bytes.next() {
                    push_in(a, &mut cur, next)?;
                }
            }
            _ => push_in(a, &mut cur, b)?,
        }
        started = true;
    }
    if let Some(q) = quote {
        return Err(SplitError::Quote(q));
    }
    if started {
        push_in(a, items, cur)?;
    }
    Ok(())
}
#[cfg(test)]
mod argument_tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use allocation::Alloc;
    fn parse(input: &[u8], how: &Split, lines: bool) -> Result<Vec<Vec<u8>>, SplitError> {
        let mut out = Vec::new();
        let a = Alloc::UNLIMITED;
        arguments(&a, input, *how, lines, &mut out)?;
        Ok(out)
    }
    fn posix_split(input: &[u8]) -> Result<Vec<Vec<u8>>, SplitError> {
        parse(input, &Split::Posix, false)
    }
    fn split(input: &[u8], how: &Split) -> Result<Vec<Vec<u8>>, SplitError> {
        parse(input, how, false)
    }
    fn lines(input: &[u8], how: &Split) -> Result<Vec<Vec<u8>>, SplitError> {
        parse(input, how, true)
    }
    fn s(v: &[&str]) -> Vec<Vec<u8>> {
        v.iter().map(|x| x.as_bytes().to_vec()).collect()
    }

    #[test]
    fn posix_splitting_honours_quotes_and_escapes() {
        assert_eq!(posix_split(b"a b\n\tc").unwrap(), s(&["a", "b", "c"]));
        assert_eq!(
            posix_split(b"'a b' \"c d\" e\\ f").unwrap(),
            s(&["a b", "c d", "e f"])
        );
        assert_eq!(posix_split(b"'' x").unwrap(), s(&["", "x"]));
        assert!(posix_split(b"'open").is_err());
        assert!(posix_split(b"\"a\nb\"").is_err());
        assert!(posix_split(b"  \n ").unwrap().is_empty());
    }

    #[test]
    fn delimited_splitting_and_lines() {
        assert_eq!(
            split(b"a b\0c\0", &Split::Delim(0)).unwrap(),
            s(&["a b", "c"])
        );
        assert_eq!(
            split(b"a,,b", &Split::Delim(b',')).unwrap(),
            s(&["a", "", "b"])
        );
        assert_eq!(lines(b"  x y\n\nz\n", &Split::Posix), Ok(s(&["x y", "z"])));

        assert_eq!(
            lines(b"  ''  \n\\\nx\n", &Split::Posix),
            Ok(s(&["  ", "", "x"]))
        );
        assert_eq!(posix_split(b"\\\nx"), Ok(s(&["\nx"])));
        assert_eq!(split(b"", &Split::Delim(0)), Ok(vec![]));
    }

    #[test]
    fn rejected_input_restores_the_destination() {
        for (mode, line) in [
            (Split::Delim(b','), true),
            (Split::Posix, true),
            (Split::Posix, false),
        ] {
            let input = b"one, two,\nthree";
            let expected = parse(input, &mode, line).unwrap();
            let run = |n| {
                let mut dest = s(&["prefix"]);
                let result = arguments(&Alloc::new(n), input, mode, line, &mut dest);
                if result.is_err() {
                    assert_eq!(result, Err(SplitError::Memory));
                    assert_eq!(dest, s(&["prefix"]));
                } else {
                    assert!(dest.iter().skip(1).eq(expected.iter()));
                }
                result
            };
            assert!(matches!((0..64).position(|n| run(n).is_ok()), Some(1..)));
            assert_eq!(run(usize::MAX), Ok(()));
        }
        let mut dest = s(&["prefix"]);
        let a = Alloc::UNLIMITED;
        assert_eq!(
            arguments(&a, b"one 'two", Split::Posix, false, &mut dest),
            Err(SplitError::Quote(b'\''))
        );
        assert_eq!(dest, s(&["prefix"]));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn newline_differences_are_counted_after_the_byte() {
        let diffs: Vec<_> = differences(b"a\nb\n", b"axy")
            .map(|d| (d.offset, d.line, d.left, d.right))
            .collect();
        assert_eq!(diffs, [(2, 1, b'\n', b'x'), (3, 2, b'b', b'y')]);
    }
    #[test]
    fn signed_bytes_and_largest_address_fit_the_line_buffer() {
        let mut buf = [0; 103];
        assert_eq!(
            dump_row(&mut buf, Radix::None, 0, Type::Signed, &[128, 255]),
            Ok(" -128   -1\n")
        );
        assert_eq!(
            dump_row(&mut buf, Radix::Oct, u64::MAX, Type::Signed, &[128; 16]).map(str::len),
            Ok(103)
        );
        assert!(dump_row(
            &mut [0; 102],
            Radix::Oct,
            u64::MAX,
            Type::Signed,
            &[128; 16]
        )
        .is_err());
    }
}
