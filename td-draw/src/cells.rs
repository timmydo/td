//! Greedy wrapping on a fixed grid, one Unicode scalar per cell.

/// Yield each row as characters borrowed from the input, collapsing
/// whitespace and splitting overlong words. Empty text gives one empty
/// row. At zero columns the one row reproduces the input verbatim.
pub fn wrap(
    text: &str,
    columns: usize,
) -> impl Iterator<Item = impl Iterator<Item = char> + '_> + '_ {
    let mut remaining = Some(Cells {
        text: if columns == 0 { text } else { text.trim() },
        collapse: columns != 0,
    });
    core::iter::from_fn(move || {
        let mut tail = remaining.take()?;
        let start = tail;
        if columns == 0 {
            return Some(start.take(usize::MAX));
        }
        // Remember the last word boundary so the next row can start
        // there without a buffer. Only split a word on an otherwise
        // empty row.
        let mut boundary = None;
        let mut width = 0;
        while width < columns {
            let Some(ch) = tail.next() else {
                return Some(start.take(width));
            };
            if ch == ' ' {
                boundary = Some((width, tail));
            }
            width += 1;
        }
        let mut peek = tail;
        match peek.next() {
            None => {}
            Some(' ') => {
                remaining = Some(peek);
            }
            Some(_) => {
                let (len, next) = boundary.unwrap_or((width, tail));
                width = len;
                remaining = Some(next);
            }
        }
        Some(start.take(width))
    })
}

/// A saved position in the source, including whitespace policy.
#[derive(Clone, Copy)]
struct Cells<'a> {
    text: &'a str,
    collapse: bool,
}

impl Iterator for Cells<'_> {
    type Item = char;

    fn next(&mut self) -> Option<char> {
        let mut chars = self.text.chars();
        let ch = chars.next()?;
        self.text = chars.as_str();
        if self.collapse && ch.is_whitespace() {
            self.text = self.text.trim_start();
            Some(' ')
        } else {
            Some(ch)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_row_can_be_read_independently() {
        let mut lines = wrap("  éé\u{2003}\t中   longword  z ", 4);
        let first = lines.next();
        assert!(lines.next().is_some_and(|line| line.eq("long".chars())));
        assert!(first.is_some_and(|line| line.eq("éé 中".chars())));
        assert!(lines.next().is_some_and(|line| line.eq("word".chars())));
        assert!(lines.next().is_some_and(|line| line.eq("z".chars())));
        assert!(lines.next().is_none());
    }

    #[test]
    fn zero_width_preserves_whitespace_and_maximum_width_collapses_it() {
        let text = " \té\n\u{2003} b  ";
        assert!(wrap(text, 0)
            .next()
            .is_some_and(|line| line.eq(text.chars())));
        assert!(wrap(text, usize::MAX)
            .next()
            .is_some_and(|line| line.eq("é b".chars())));
    }
}
