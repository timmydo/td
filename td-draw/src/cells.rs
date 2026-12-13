//! Greedy wrapping on a fixed grid, one Unicode scalar per cell.

/// Yield each row as characters borrowed from the input, collapsing
/// whitespace and splitting overlong words. Empty text gives one empty
/// row. At zero columns the one row reproduces the input verbatim.
pub fn wrap(
    text: &str,
    columns: usize,
) -> impl Iterator<Item = impl Iterator<Item = char> + '_> + '_ {
    rows(
        Cells {
            text: if columns == 0 { text } else { text.trim() },
            collapse: columns != 0,
            ..Cells::default()
        },
        columns,
    )
}

fn rows(
    source: Cells<'_>,
    columns: usize,
) -> impl Iterator<Item = impl Iterator<Item = char> + '_> + '_ {
    let mut remaining = Some(source);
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

/// A key description trimmed and capitalized, with a final period if
/// the source has no closing punctuation. Inner whitespace is unchanged.
pub fn sentence(text: &str) -> impl Iterator<Item = char> + '_ {
    Cells::sentence(text)
}

/// The widest keys column the lines pad to; a wider keys cell runs into
/// its description, two spaces after it.
pub const MAX_KEYS_COLUMN: usize = 24;
/// The narrowest description a wrapped row keeps: below it the
/// description runs on and the list clips it.
pub const MIN_WRAP: usize = 16;

/// Shared column geometry for all rows of a key list.
#[derive(Clone, Copy, Debug)]
pub struct KeyLayout {
    width: usize,
    columns: usize,
}

impl KeyLayout {
    /// Measure the keys across all sections before wrapping descriptions.
    pub fn new<'a>(keys: impl IntoIterator<Item = &'a str>, columns: usize) -> Self {
        let width = keys
            .into_iter()
            .map(|key| key.chars().take(MAX_KEYS_COLUMN).count())
            .max()
            .unwrap_or(0);
        Self { width, columns }
    }

    /// Yield one or more indented lines for a row. Overlong keys reduce
    /// this description's room but never widen the continuation indent.
    pub fn row<'a>(
        self,
        keys: &'a str,
        what: &'a str,
    ) -> impl Iterator<Item = impl Iterator<Item = char> + 'a> + 'a {
        let key_len = keys.chars().count();
        let room = self
            .columns
            .saturating_sub(self.width.max(key_len))
            .saturating_sub(4)
            .max(MIN_WRAP);
        let source = Cells {
            collapse: true,
            ..Cells::sentence(what)
        };
        rows(source, room).enumerate().map(move |(index, body)| {
            let (label, used) = if index == 0 { (keys, key_len) } else { ("", 0) };
            let pad = self.width.saturating_sub(used) + 2;
            "  ".chars()
                .chain(label.chars())
                .chain(core::iter::repeat_n(' ', pad))
                .chain(body)
        })
    }
}

/// A saved position in the source, including whitespace policy.
#[derive(Clone, Copy, Default)]
struct Cells<'a> {
    text: &'a str,
    collapse: bool,
    initial: Option<char>,
    suffix: Option<char>,
}

impl<'a> Cells<'a> {
    fn sentence(text: &'a str) -> Self {
        let text = text.trim();
        let mut chars = text.chars();
        let initial = chars.next().map(|ch| ch.to_ascii_uppercase());
        Self {
            text: chars.as_str(),
            initial,
            suffix: (initial.is_some() && !text.ends_with(['.', '?', '!', ':'])).then_some('.'),
            collapse: false,
        }
    }
}

impl Iterator for Cells<'_> {
    type Item = char;

    fn next(&mut self) -> Option<char> {
        if let Some(initial) = self.initial.take() {
            return Some(initial);
        }
        let mut chars = self.text.chars();
        let Some(ch) = chars.next() else {
            return self.suffix.take();
        };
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
    fn key_rows_count_the_final_period_and_keep_blank_rows() {
        let layout = KeyLayout::new(["é", "Esc"], 0);
        let mut lines = layout.row("é", "abcdefghijklmnop");
        assert!(lines
            .next()
            .is_some_and(|line| line.eq("  é    Abcdefghijklmnop".chars())));
        assert!(lines.next().is_some_and(|line| line.eq("       .".chars())));
        assert!(lines.next().is_none());
        assert!(layout
            .row("", "  ")
            .next()
            .is_some_and(|line| line.eq("       ".chars())));
    }

    #[test]
    fn sentence_keeps_inner_whitespace_and_non_ascii_initials() {
        for (input, expected) in [
            ("\u{2003}x \n y ", "X \n y."),
            ("  élan  ", "élan."),
            ("λ?", "λ?"),
            ("a", "A."),
            (" \t ", ""),
        ] {
            assert!(sentence(input).eq(expected.chars()), "{input:?}");
        }
    }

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
