//! Byte comparison and octal dump formatting.
use crate::allocation::format_into;
use core::fmt;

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
