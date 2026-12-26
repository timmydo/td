//! The lines that differ between two texts, by Myers' algorithm in linear
//! space: its work follows the number of changed lines, not the texts.
use crate::pack::Error;

use td_alloc::{push_in, Reservations};
use td_std::vec::Vec;

/// A line comparison is a step, and one more for each this many bytes.
const STEP: usize = 64;
/// How many edits `near` follows from either end of a range before it
/// splits the range where it got furthest: an edit of up to twice as many
/// lines is a shortest one, and a longer one costs at most about this many
/// steps a line.
const REACH: usize = 256;

/// How far each diagonal's path has come, None once it left the texts.
type Paths = [Option<usize>];

/// Lines `old` of the first text became lines `new` of the second.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Hunk {
    pub old: (usize, usize),
    pub new: (usize, usize),
}

/// The shortest edit from `old` to `new`, as hunks in order. None is an edit
/// past the step bound.
pub fn shortest(
    admission: &impl Reservations,
    old: &[&[u8]],
    new: &[&[u8]],
    steps: &mut usize,
) -> Result<Option<Vec<Hunk>>, Error> {
    edit(admission, old, new, usize::MAX, steps)
}

/// An edit from `old` to `new` as hunks in order, always the same one for
/// the same texts and steps: a shortest one where few lines changed
/// together, and where the steps run out one hunk for the lines left.
pub fn near(
    admission: &impl Reservations,
    old: &[&[u8]],
    new: &[&[u8]],
    steps: &mut usize,
) -> Result<Vec<Hunk>, Error> {
    edit(admission, old, new, REACH, steps)?.ok_or(Error::Index)
}

/// With a finite `reach` a hunk stands for what the steps do not cover.
fn edit(
    admission: &impl Reservations,
    old: &[&[u8]],
    new: &[&[u8]],
    reach: usize,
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
        if i == n && j == m {
            continue;
        }
        let mut split = None;
        if i < n && j < m {
            let (a, b) = (
                old.get(i..n).ok_or(Error::Index)?,
                new.get(j..m).ok_or(Error::Index)?,
            );
            if ahead.is_empty() {
                let size = (a.len() + b.len()).div_ceil(2).min(reach) * 2 + 4;
                ahead = td_alloc::filled_vec(admission, size, None)?;
                back = td_alloc::filled_vec(admission, size, None)?;
            }
            split = middle(a, b, reach, &mut ahead, &mut back, steps)?;
            if split.is_none() && reach == usize::MAX {
                return Ok(None);
            }
        }
        if let Some((x, y)) = split {
            // The first half is taken next, so hunks come out in order.
            push_in(admission, &mut todo, (i + x, n, j + y, m))?;
            push_in(admission, &mut todo, (i, i + x, j, j + y))?;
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

/// A point on a shortest edit about halfway through it, or past `reach` the
/// one that got furthest. Neither end of the texts matches, so it is never a
/// corner. None is the step bound.
fn middle(
    a: &[&[u8]],
    b: &[&[u8]],
    reach: usize,
    ahead: &mut Paths,
    back: &mut Paths,
    steps: &mut usize,
) -> Result<Option<(usize, usize)>, Error> {
    let (n, m) = (a.len(), b.len());
    let delta = n as isize - m as isize;
    let most = (n + m).div_ceil(2).min(reach);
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
    // The path that covers the most lines of both texts, and of those the
    // one that took about as many of either.
    let mut best = None;
    let last = most as isize;
    for forward in [true, false] {
        let paths = if forward { &*ahead } else { &*back };
        for k in (-last..=last).step_by(2) {
            let slot = zero.checked_add_signed(k).ok_or(Error::Index)?;
            let Some(x) = paths.get(slot).copied().flatten() else {
                continue;
            };
            let y = x.checked_add_signed(-k).ok_or(Error::Index)?;
            let rank = (x + y, -k.abs());
            if best.is_none_or(|(other, _)| rank > other) {
                best = Some((rank, if forward { (x, y) } else { (n - x, m - y) }));
            }
        }
    }
    best.map(|(_, at)| Some(at)).ok_or(Error::Index)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use td_alloc::Alloc;

    static ALLOC: Alloc = Alloc::UNLIMITED;

    /// Rebuild `new` from `old` and the hunks, and count the edited lines.
    fn applied(old: &[&[u8]], new: &[&[u8]], hunks: &[Hunk]) -> usize {
        let (mut built, mut at, mut edits) = (Vec::new(), 0, 0);
        for (i, h) in hunks.iter().enumerate() {
            assert!(h.old.0 > at || (i == 0 && h.old.0 == at), "{hunks:?}");
            built.extend_from_slice(&old[at..h.old.0]);
            assert_eq!(built.len(), h.new.0);
            built.extend_from_slice(&new[h.new.0..h.new.1]);
            edits += h.old.1 - h.old.0 + h.new.1 - h.new.0;
            at = h.old.1;
        }
        built.extend_from_slice(&old[at..]);
        assert_eq!(built, new);
        edits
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
                let got = shortest(&ALLOC, old, new, &mut usize::MAX.clone())
                    .unwrap()
                    .unwrap();
                let edits = applied(old, new, &got);
                assert_eq!(near(&ALLOC, old, new, &mut usize::MAX.clone()), Ok(got));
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
                // A short reach and step bound still give an edit.
                for mut steps in [9, usize::MAX] {
                    let got = edit(&ALLOC, old, new, 1, &mut steps);
                    applied(old, new, &got.unwrap().unwrap());
                }
            }
        }
    }

    #[test]
    fn the_step_bound_ends_a_shortest_edit_and_not_a_near_one() {
        let old: Vec<&[u8]> = vec![b"a"; 40];
        let new: Vec<&[u8]> = vec![b"b"; 40];
        assert_eq!(shortest(&ALLOC, &old, &new, &mut 100).unwrap(), None);
        let whole = Hunk {
            old: (0, 40),
            new: (0, 40),
        };
        assert_eq!(near(&ALLOC, &old, &new, &mut 100).unwrap(), [whole]);
    }

    // A rewrite far past the reach costs a bounded number of steps a line
    // and keeps the lines both texts have.
    #[test]
    fn a_long_rewrite_is_split_and_bounded() {
        let line = |c: char, i: usize| format!("{c}{i}\n").into_bytes();
        let text = |c: char| -> Vec<Vec<u8>> {
            (0..20_000)
                .map(|i| line(if i % 100 == 0 { 'k' } else { c }, i))
                .collect()
        };
        let (old, new) = (text('a'), text('b'));
        let old: Vec<&[u8]> = old.iter().map(|l| l.as_slice()).collect();
        let new: Vec<&[u8]> = new.iter().map(|l| l.as_slice()).collect();
        let mut steps = usize::MAX;
        let got = near(&ALLOC, &old, &new, &mut steps).unwrap();
        let spent = usize::MAX - steps;
        assert_eq!(applied(&old, &new, &got), 2 * 19_800);
        eprintln!("{spent} steps");
        assert!(spent < 40_000 * 3 * REACH, "{spent}");
    }
}
