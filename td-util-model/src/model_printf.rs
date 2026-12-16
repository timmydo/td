//! Repeated printf formats and boot marker escapes.
use crate::allocation::{self, Reservations};
use td_std::prelude::*;

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    Unsupported(char),
    Trailing,
    Memory,
}
impl From<allocation::Error> for Error {
    fn from(_: allocation::Error) -> Self {
        Self::Memory
    }
}
/// POSIX reuses the format until the operands run out; with none it runs once
/// and `%s` is empty. Both matter: `printf '%s\n' a b` is two lines.
pub fn render(
    a: &impl Reservations,
    format: &str,
    operands: &[String],
    out: &mut String,
) -> Result<(), Error> {
    let before = out.len();
    let mut next = 0usize;
    loop {
        let consumed = match pass(a, format, operands, &mut next, out) {
            Ok(n) => n,
            Err(e) => {
                out.truncate(before);
                return Err(e);
            }
        };
        if next >= operands.len() || consumed == 0 {
            return Ok(());
        }
    }
}

/// One pass over the format. Returns how many operands it consumed, so a format
/// with no conversions terminates instead of looping on the same operand.
fn pass(
    admission: &impl Reservations,
    format: &str,
    operands: &[String],
    next: &mut usize,
    out: &mut String,
) -> Result<usize, Error> {
    let push = |out: &mut String, c: char| {
        allocation::push_str_in(admission, out, c.encode_utf8(&mut [0; 4]))
    };
    let mut consumed = 0usize;
    let mut chars = format.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.next() {
                Some('n') => push(out, '\n')?,
                Some('t') => push(out, '\t')?,
                Some('r') => push(out, '\r')?,
                Some('0') => push(out, '\0')?,
                Some('\\') => push(out, '\\')?,
                // An unknown escape stays literal, as dash's printf does.
                Some(other) => {
                    push(out, '\\')?;
                    push(out, other)?;
                }
                None => push(out, '\\')?,
            },
            '%' => match chars.next() {
                Some('s') => {
                    if let Some(a) = operands.get(*next) {
                        allocation::push_str_in(admission, out, a)?;
                    }
                    *next = next.saturating_add(1);
                    consumed = consumed.saturating_add(1);
                }
                Some('%') => push(out, '%')?,
                Some(other) => return Err(Error::Unsupported(other)),
                None => return Err(Error::Trailing),
            },
            other => push(out, other)?,
        }
    }
    Ok(consumed)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn refusal_or_invalid_format_keeps_the_prefix() {
        let mut out = String::from("prefix");
        let unlimited = allocation::Alloc::UNLIMITED;
        assert_eq!(
            render(&unlimited, "ok%d", &[], &mut out),
            Err(Error::Unsupported('d'))
        );
        assert_eq!(out, "prefix");
        let operands = ["🦀".repeat(32), "x".repeat(4096), "b".repeat(8192)];
        let expected = format!("prefix{}", operands.join(""));
        let mut success = false;
        for n in 0..64 {
            let mut out = String::from("prefix");
            match render(&allocation::Alloc::new(n), "%s", &operands, &mut out) {
                Err(err) => {
                    assert_eq!(err, Error::Memory);
                    assert_eq!(out, "prefix");
                }
                Ok(()) => {
                    assert_eq!(out, expected);
                    success = true;
                    break;
                }
            }
        }
        assert!(success);
        assert_eq!(render(&unlimited, "%s", &operands, &mut out), Ok(()));
        assert_eq!(out, expected);
    }
}
