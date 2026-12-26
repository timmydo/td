//! Three-way merge of a text file by lines.
use super::*;
use crate::lines::{shortest, Hunk};

/// The most bytes and lines one text may hold. Past them the file is a
/// conflict.
pub(super) const MAX_TEXT: usize = 2 << 20;
const MAX_LINES: usize = 65_536;

/// Combine what two sides made of `base`. None is a conflict: both changed
/// the same or adjoining lines differently, a text is binary or past the
/// bounds, or `steps` ran out.
pub(super) fn merge(
    admission: &impl Reservations,
    base: &[u8],
    ours: &[u8],
    theirs: &[u8],
    steps: &mut usize,
) -> Result<Option<Vec<u8>>, Error> {
    let (Some(base), Some(ours), Some(theirs)) = (
        split(admission, base)?,
        split(admission, ours)?,
        split(admission, theirs)?,
    ) else {
        return Ok(None);
    };
    let (Some(a), Some(b)) = (
        shortest(admission, &base, &ours, steps)?,
        shortest(admission, &base, &theirs, steps)?,
    ) else {
        return Ok(None);
    };
    let mut out = Merged::default();
    let mut at = 0;
    let (mut left, mut right) = (a.as_slice(), b.as_slice());
    loop {
        let start = match (left.first(), right.first()) {
            (Some(a), Some(b)) => a.old.0.min(b.old.0),
            (Some(h), None) | (None, Some(h)) => h.old.0,
            (None, None) => break,
        };
        // Hunks that overlap or adjoin decide the same place together.
        let mut end = start;
        let (mut mine, mut other) = (0, 0);
        loop {
            let next = |side: &[Hunk], taken: usize| {
                side.get(taken).filter(|h| h.old.0 <= end).map(|h| h.old.1)
            };
            if let Some(to) = next(left, mine) {
                (end, mine) = (end.max(to), mine + 1);
            } else if let Some(to) = next(right, other) {
                (end, other) = (end.max(to), other + 1);
            } else {
                break;
            }
        }
        let kept = out.add(admission, &base, (at, start))?;
        let ((a, l), (b, r)) = (
            left.split_at_checked(mine).ok_or(Error::Index)?,
            right.split_at_checked(other).ok_or(Error::Index)?,
        );
        let result = match (range(a, start, end)?, range(b, start, end)?) {
            (Some(a), Some(b)) => {
                if ours.get(a.0..a.1) != theirs.get(b.0..b.1) {
                    return Ok(None);
                }
                (&ours, a)
            }
            (Some(a), None) => (&ours, a),
            (None, Some(b)) => (&theirs, b),
            (None, None) => return Err(Error::Index),
        };
        if !kept || !out.add(admission, result.0, result.1)? {
            return Ok(None);
        }
        (left, right, at) = (l, r, end);
    }
    let fits = out.add(admission, &base, (at, base.len()))?;
    Ok(fits.then_some(out.text))
}

/// The side's lines for base lines `start..end`, which its hunks lie in.
fn range(hunks: &[Hunk], start: usize, end: usize) -> Result<Option<(usize, usize)>, Error> {
    let (Some(first), Some(last)) = (hunks.first(), hunks.last()) else {
        return Ok(None);
    };
    let from = first.new.0.checked_sub(first.old.0 - start);
    Ok(Some((
        from.ok_or(Error::Index)?,
        last.new.1 + (end - last.old.1),
    )))
}

#[derive(Default)]
struct Merged {
    text: Vec<u8>,
    lines: usize,
}

impl Merged {
    /// Add lines, unless the result would pass a text's bounds.
    fn add(
        &mut self,
        admission: &impl Reservations,
        lines: &[&[u8]],
        (from, to): (usize, usize),
    ) -> Result<bool, Error> {
        for line in lines.get(from..to).ok_or(Error::Index)? {
            if self.lines == MAX_LINES || self.text.len() + line.len() > MAX_TEXT {
                return Ok(false);
            }
            self.lines += 1;
            extend_from_slice_in(admission, &mut self.text, line)?;
        }
        Ok(true)
    }
}

fn split<'a>(
    admission: &impl Reservations,
    text: &'a [u8],
) -> Result<Option<Vec<&'a [u8]>>, Error> {
    if text.len() > MAX_TEXT || text.contains(&0) {
        return Ok(None);
    }
    let mut lines = Vec::new();
    for line in text.split_inclusive(|b| *b == b'\n') {
        if lines.len() == MAX_LINES {
            return Ok(None);
        }
        push_in(admission, &mut lines, line)?;
    }
    Ok(Some(lines))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use td_alloc::Alloc;

    static ALLOC: Alloc = Alloc::UNLIMITED;

    fn text(base: &str, ours: &str, theirs: &str) -> Option<String> {
        let spread = |s: &str| s.chars().flat_map(|c| [c, '\n']).collect::<String>();
        let run = |a: &str, b: &str| {
            merge(
                &ALLOC,
                spread(base).as_bytes(),
                a.as_bytes(),
                b.as_bytes(),
                &mut usize::MAX.clone(),
            )
            .unwrap()
            .map(|v| String::from_utf8(v).unwrap().replace('\n', ""))
        };
        let (a, b) = (spread(ours), spread(theirs));
        let one = run(&a, &b);
        assert_eq!(one, run(&b, &a), "{base} {ours} {theirs}");
        one
    }

    #[test]
    fn edits_apart_combine_and_edits_that_touch_do_not() {
        for (base, ours, theirs, want) in [
            ("abcdef", "aXcdef", "abcdYf", Some("aXcdYf")),
            ("abcdef", "Xabcdef", "abcdefY", Some("XabcdefY")),
            ("abcdef", "acdef", "abcdf", Some("acdf")),
            ("abcdef", "aXcdef", "aXcdef", Some("aXcdef")),
            ("abcdef", "aXcdeZ", "aXcdef", Some("aXcdeZ")),
            // A line apart is apart; next to each other is not.
            ("abcdef", "aXcdef", "abcYef", Some("aXcYef")),
            ("abcdef", "aXcdef", "abYdef", None),
            ("abcdef", "aXcdef", "aYcdef", None),
            ("abcdef", "abXcdef", "abYcdef", None),
            ("abcdef", "acdef", "aYcdef", None),
            // One wide edit over two of the other side.
            ("abcdefgh", "aWgh", "abXdYfgh", None),
            ("", "a", "b", None),
            ("", "a", "a", Some("a")),
        ] {
            assert_eq!(
                text(base, ours, theirs).as_deref(),
                want,
                "{base} {ours} {theirs}"
            );
        }
    }

    #[test]
    fn a_missing_last_line_feed_is_part_of_its_line() {
        let run = |b: &str, o: &str, t: &str| {
            merge(
                &ALLOC,
                b.as_bytes(),
                o.as_bytes(),
                t.as_bytes(),
                &mut usize::MAX.clone(),
            )
            .unwrap()
        };
        assert_eq!(
            run("a\nb\nc", "A\nb\nc", "a\nb\nc\nd\n").unwrap(),
            b"A\nb\nc\nd\n"
        );
        assert_eq!(run("a\nb\nc\n", "a\nb\nc", "a\nb\nc\nd\n"), None);
    }

    #[test]
    fn binary_and_oversized_texts_are_conflicts() {
        let run =
            |b: &[u8], o: &[u8], t: &[u8]| merge(&ALLOC, b, o, t, &mut usize::MAX.clone()).unwrap();
        assert_eq!(run(b"a\nb\nc\n", b"\0\nb\nc\n", b"a\nb\nd\n"), None);
        let long = vec![b'x'; MAX_TEXT + 1];
        assert_eq!(run(b"a\nb\nc\n", &long, b"a\nb\nd\n"), None);
        let many = b"\n".repeat(MAX_LINES + 1);
        assert_eq!(run(b"a\nb\nc\n", &many, b"a\nb\nd\n"), None);
        // Each side fits and the two together do not, by lines or bytes.
        let lines = |c: &str| format!("{c}\n").repeat(40_000);
        let (a, b) = (
            lines("x") + "a\nb\nc\n",
            "a\nb\nc\n".to_owned() + &lines("y"),
        );
        assert_eq!(run(b"a\nb\nc\n", a.as_bytes(), b.as_bytes()), None);
        let half = |c: u8| [vec![c; MAX_TEXT / 2], b"\n".to_vec()].concat();
        let base = b"a\nb\nc\n".to_vec();
        let (a, b) = (
            [half(b'x'), base.clone()].concat(),
            [base.clone(), half(b'y')].concat(),
        );
        assert_eq!(run(&base, &a, &b), None);
    }

    #[test]
    fn the_step_bound_is_a_conflict() {
        let (base, ours) = ("a\n".repeat(40), "b\n".repeat(40));
        let run = |steps: usize| {
            let (base, ours) = (base.as_bytes(), ours.as_bytes());
            merge(&ALLOC, base, ours, base, &mut steps.clone()).unwrap()
        };
        assert_eq!(run(100), None);
        assert_eq!(run(usize::MAX).as_deref(), Some(ours.as_bytes()));
    }
}
