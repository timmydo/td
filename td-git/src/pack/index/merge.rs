//! Three-way merge of a text file by lines.
use super::*;

/// The most bytes and lines one text may hold. Past them the file is a
/// conflict.
pub(super) const MAX_TEXT: usize = 2 << 20;
const MAX_LINES: usize = 65_536;
/// A line comparison is a step, and one more for each this many bytes.
const STEP: usize = 64;

/// How far each diagonal's path has come, None once it left the texts.
type Paths = [Option<usize>];

/// Lines `old` of the base became lines `new` of one side.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Hunk {
    old: (usize, usize),
    new: (usize, usize),
}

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
        hunks(admission, &base, &ours, steps)?,
        hunks(admission, &base, &theirs, steps)?,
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

/// The shortest edit from `old` to `new`, by Myers' algorithm in linear
/// space, as hunks in order. None is an edit past the step bound.
fn hunks(
    admission: &impl Reservations,
    old: &[&[u8]],
    new: &[&[u8]],
    steps: &mut usize,
) -> Result<Option<Vec<Hunk>>, Error> {
    let mut found: Vec<Hunk> = Vec::new();
    let mut todo = Vec::new();
    push_in(admission, &mut todo, (0, old.len(), 0, new.len()))?;
    // Sized for the first range that needs them, which holds the others.
    let (mut ahead, mut back) = (Vec::new(), Vec::new());
    while let Some((mut i, mut n, mut j, mut m)) = todo.pop() {
        while i < n && j < m && old.get(i) == new.get(j) {
            (i, j) = (i + 1, j + 1);
        }
        while i < n && j < m && old.get(n - 1) == new.get(m - 1) {
            (n, m) = (n - 1, m - 1);
        }
        if i == n || j == m {
            if i == n && j == m {
                continue;
            }
            match found.last_mut() {
                Some(h) if h.old.1 == i && h.new.1 == j => (h.old.1, h.new.1) = (n, m),
                _ => push_in(
                    admission,
                    &mut found,
                    Hunk {
                        old: (i, n),
                        new: (j, m),
                    },
                )?,
            }
            continue;
        }
        let (a, b) = (
            old.get(i..n).ok_or(Error::Index)?,
            new.get(j..m).ok_or(Error::Index)?,
        );
        if ahead.is_empty() {
            let size = a.len() + b.len() + 4;
            ahead = td_alloc::filled_vec(admission, size, None)?;
            back = td_alloc::filled_vec(admission, size, None)?;
        }
        let Some((x, y)) = middle(a, b, &mut ahead, &mut back, steps)? else {
            return Ok(None);
        };
        // The first half is taken next, so hunks come out in order.
        push_in(admission, &mut todo, (i + x, n, j + y, m))?;
        push_in(admission, &mut todo, (i, i + x, j, j + y))?;
    }
    Ok(Some(found))
}

/// One more edit for the path on diagonal `k`: from `k + 1` it takes a line
/// of the second text, from `k - 1` one of the first.
fn step(
    paths: &Paths,
    zero: usize,
    (d, k): (isize, isize),
    (n, m): (usize, usize),
) -> Option<usize> {
    if d == 0 {
        return Some(0);
    }
    let from = |k| paths.get(zero.checked_add_signed(k)?).copied().flatten();
    let down = (k < d).then(|| from(k + 1)).flatten();
    let right = (k > -d).then(|| from(k - 1)).flatten().map(|x| x + 1);
    let fits = |x: &usize| *x <= n && x.checked_add_signed(-k).is_some_and(|y| y <= m);
    down.filter(fits).max(right.filter(fits))
}

/// A point on a shortest edit about halfway through it. Neither end of the
/// texts matches, so it is never a corner. None is the step bound.
fn middle(
    a: &[&[u8]],
    b: &[&[u8]],
    ahead: &mut Paths,
    back: &mut Paths,
    steps: &mut usize,
) -> Result<Option<(usize, usize)>, Error> {
    let (n, m) = (a.len(), b.len());
    let delta = n as isize - m as isize;
    let most = (n + m).div_ceil(2);
    let zero = most + 1;
    for d in 0..=most as isize {
        for forward in [true, false] {
            for k in (-d..=d).step_by(2) {
                let paths = if forward { &mut *ahead } else { &mut *back };
                let mut at = step(paths, zero, (d, k), (n, m));
                let mut cost = 1;
                if let Some(x) = &mut at {
                    let mut y = x.checked_add_signed(-k).ok_or(Error::Index)?;
                    while *x < n && y < m {
                        let (left, right) = if forward {
                            (a.get(*x), b.get(y))
                        } else {
                            (a.get(n - 1 - *x), b.get(m - 1 - y))
                        };
                        cost += 1 + left.map_or(0, |line| line.len() / STEP);
                        if left != right {
                            break;
                        }
                        (*x, y) = (*x + 1, y + 1);
                    }
                }
                let slot = zero.checked_add_signed(k).ok_or(Error::Index)?;
                *paths.get_mut(slot).ok_or(Error::Index)? = at;
                let Some(left) = steps.checked_sub(cost) else {
                    return Ok(None);
                };
                *steps = left;
                // The two paths meet on one diagonal, counted from either
                // end. The other side has made d - 1 edits or d.
                let (mirror, made) = (delta - k, if forward { d - 1 } else { d });
                if mirror.abs() > made || (mirror - made) % 2 != 0 {
                    continue;
                }
                let other = if forward { &*back } else { &*ahead };
                let met = zero
                    .checked_add_signed(mirror)
                    .and_then(|i| other.get(i).copied().flatten());
                if let (Some(x), Some(met)) = (at, met) {
                    if x + met >= n {
                        let y = x.checked_add_signed(-k).ok_or(Error::Index)?;
                        return Ok(Some(if forward { (x, y) } else { (n - x, m - y) }));
                    }
                }
            }
        }
    }
    Err(Error::Index)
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

    // Every pair of short texts: the hunks rebuild the new text and are as
    // few edits as the longest common subsequence allows.
    #[test]
    fn hunks_are_a_shortest_edit() {
        let words = |n: usize| -> Vec<Vec<&'static [u8]>> {
            let mut all: Vec<Vec<&[u8]>> = vec![vec![]];
            let mut from = 0;
            for _ in 0..n {
                let upto = all.len();
                for i in from..upto {
                    for c in [b"a", b"b", b"c"] {
                        all.push([all[i].clone(), vec![c.as_slice()]].concat());
                    }
                }
                from = upto;
            }
            all
        };
        let all = words(5);
        for old in &all {
            for new in &all {
                let got = hunks(&ALLOC, old, new, &mut usize::MAX.clone())
                    .unwrap()
                    .unwrap();
                let (mut built, mut at, mut edits) = (Vec::new(), 0, 0);
                for h in &got {
                    assert!(h.old.0 >= at && (h.old != (0, 0) || at == 0));
                    built.extend_from_slice(&old[at..h.old.0]);
                    assert_eq!(built.len(), h.new.0);
                    built.extend_from_slice(&new[h.new.0..h.new.1]);
                    edits += h.old.1 - h.old.0 + h.new.1 - h.new.0;
                    at = h.old.1;
                }
                built.extend_from_slice(&old[at..]);
                assert_eq!(&built, new);
                let mut table = vec![vec![0usize; new.len() + 1]; old.len() + 1];
                for (i, x) in old.iter().enumerate() {
                    for (j, y) in new.iter().enumerate() {
                        table[i + 1][j + 1] = if x == y {
                            table[i][j] + 1
                        } else {
                            table[i][j + 1].max(table[i + 1][j])
                        };
                    }
                }
                let same = table[old.len()][new.len()];
                assert_eq!(edits, old.len() + new.len() - 2 * same, "{old:?} {new:?}");
            }
        }
    }

    #[test]
    fn the_step_bound_is_a_conflict() {
        let old: Vec<&[u8]> = vec![b"a"; 40];
        let new: Vec<&[u8]> = vec![b"b"; 40];
        assert_eq!(hunks(&ALLOC, &old, &new, &mut 100).unwrap(), None);
    }
}
