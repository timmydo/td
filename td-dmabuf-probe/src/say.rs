//! Marks on a console other programs write to as well.

use std::fmt::{self, Write as _};
use std::io::Write as _;

/// Longer lines, of a failure, are cut.
const MAX_LINE: usize = 1024;

/// One line with a newline before and after it.
struct Line {
    bytes: [u8; MAX_LINE],
    len: usize,
}

impl fmt::Write for Line {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        // The last byte is the newline's.
        for (to, from) in self
            .bytes
            .iter_mut()
            .take(MAX_LINE - 1)
            .skip(self.len)
            .zip(text.bytes())
        {
            *to = from;
            self.len += 1;
        }
        Ok(())
    }
}

fn line(text: fmt::Arguments<'_>, out: &mut impl std::io::Write) -> std::io::Result<()> {
    let mut line = Line {
        bytes: [b'\n'; MAX_LINE],
        len: 1,
    };
    // Cutting it is no error.
    let _ = line.write_fmt(text);
    // The newline after it is there already.
    out.write_all(line.bytes.get(..=line.len).unwrap_or_default())
}

/// Print a mark in one write that begins and ends with a newline. Another
/// program's line may stand unfinished on the console, and what follows it
/// there is no line of its own.
pub fn mark(text: fmt::Arguments<'_>) {
    let mut out = std::io::stdout().lock();
    // A mark that is missing fails the check.
    let _ = line(text, &mut out).and_then(|()| out.flush());
}

/// `println!` for a mark.
macro_rules! say {
    ($($text:tt)*) => {
        $crate::say::mark(format_args!($($text)*))
    };
}
pub(crate) use say;

#[cfg(test)]
mod tests {
    use super::*;

    /// Another program's console, half a line on it, and every write to it.
    #[derive(Default)]
    struct Console(Vec<Vec<u8>>);

    impl std::io::Write for Console {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.push(bytes.to_vec());
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Behind the buffer standard output has, too.
    #[test]
    fn a_mark_is_one_write_and_a_line_of_its_own() {
        let mut out = std::io::LineWriter::new(Console(vec![b"other: half".to_vec()]));
        line(format_args!("MARK pixel={:06x}", 0x33cc99), &mut out).unwrap();
        line(format_args!("END"), &mut out).unwrap();
        let writes = &out.get_ref().0;
        assert_eq!(writes[1..], [&b"\nMARK pixel=33cc99\n"[..], b"\nEND\n"]);
        let console = String::from_utf8(writes.concat()).unwrap();
        assert!(console.lines().any(|line| line == "END"));
        assert!(console.lines().any(|line| line == "MARK pixel=33cc99"));
    }

    #[test]
    fn a_line_past_the_bound_is_cut_and_still_ends() {
        let mut out = Console::default();
        line(format_args!("{}", "x".repeat(MAX_LINE * 2)), &mut out).unwrap();
        assert_eq!(out.0.len(), 1);
        assert_eq!(out.0[0].len(), MAX_LINE);
        assert!(out.0[0].starts_with(b"\nx") && out.0[0].ends_with(b"x\n"));
    }
}
