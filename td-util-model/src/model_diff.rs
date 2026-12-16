//! Myers diff on interned line numbers.
use crate::allocation::{self, filled_vec, push_in, Error, Reservations};
use td_std::prelude::*;
/// One step of the edit script: keep a[i]==b[j], delete a[i], insert b[j].
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Op {
    Keep,
    Del,
    Ins,
}

/// Sort borrowed lines to intern them without allocating a hash table.
/// Equal lines receive one ID regardless of their order in the sort.
pub fn script(
    alloc: &impl Reservations,
    a: &[&[u8]],
    b: &[&[u8]],
    ops: &mut Vec<Op>,
) -> Result<(), Error> {
    // The common ends first, matched as they stand, so the filter below
    // cannot pair a line inside the change with its twin outside it.
    let head = a.iter().zip(b).take_while(|(x, y)| x == y).count();
    let tail = a
        .get(head..)
        .unwrap_or(&[])
        .iter()
        .rev()
        .zip(b.get(head..).unwrap_or(&[]).iter().rev())
        .take_while(|(x, y)| x == y)
        .count();
    let a = a.get(head..a.len() - tail).ok_or(Error)?;
    let b = b.get(head..b.len() - tail).ok_or(Error)?;
    let total = a.len().checked_add(b.len()).ok_or(Error)?;
    let mut ids = filled_vec(alloc, total, 0usize)?;
    {
        let mut sorted = allocation::with_capacity_in(alloc, total)?;
        for (i, line) in a.iter().chain(b).enumerate() {
            push_in(alloc, &mut sorted, (i, *line))?;
        }
        sorted.sort_unstable_by(|x, y| x.1.cmp(y.1));
        let mut prev = None;
        let mut id = 0;
        for (index, (i, line)) in sorted.into_iter().enumerate() {
            if prev != Some(line) {
                id = index;
                prev = Some(line);
            }
            *ids.get_mut(i).ok_or(Error)? = id;
        }
    }
    let (left, right) = ids.split_at_checked(a.len()).ok_or(Error)?;
    edits(alloc, left, right, (head, tail), ops)
}

/// Append a shortest edit script. IDs must be below the combined line count.
fn edits(
    alloc: &impl Reservations,
    ma: &[usize],
    mb: &[usize],
    (head, tail): (usize, usize),
    ops: &mut Vec<Op>,
) -> Result<(), Error> {
    let total = ma.len().checked_add(mb.len()).ok_or(Error)?;
    let mut matched = filled_vec(alloc, ma.len(), false)?;
    let mut pair = filled_vec(alloc, ma.len(), usize::MAX)?;
    // A line absent from the other side is in no common subsequence, so the
    // LCS of what is left is the LCS of the whole, and the edit stays minimal.
    // Two files with nothing in common then cost nothing to compare.
    let count = ma
        .iter()
        .chain(mb)
        .copied()
        .max()
        .map_or(0, |id| id.saturating_add(1));
    if count > total {
        return Err(Error);
    }
    let mut seen = filled_vec(alloc, count, 0u8)?;
    for (lines, bit) in [(ma, 1), (mb, 2)] {
        for &id in lines {
            *seen.get_mut(id).ok_or(Error)? |= bit;
        }
    }

    let filter = |lines: &[usize]| -> Result<_, Error> {
        let (mut indices, mut values) = (Vec::new(), Vec::new());
        for (i, &id) in lines.iter().enumerate() {
            if seen.get(id) == Some(&3) {
                push_in(alloc, &mut indices, i)?;
                push_in(alloc, &mut values, id)?;
            }
        }
        Ok((indices, values))
    };
    let (ka, fa) = filter(ma)?;
    let (kb, fb) = filter(mb)?;
    let mut fmatched = filled_vec(alloc, fa.len(), false)?;
    let mut fpair = filled_vec(alloc, fa.len(), usize::MAX)?;
    let mut scratch = Search::default();
    lcs(
        &fa,
        &fb,
        0,
        fa.len(),
        0,
        fb.len(),
        &mut fmatched,
        &mut fpair,
        &mut scratch,
        alloc,
    )?;
    for (k, &i) in ka.iter().enumerate() {
        if fmatched.get(k) == Some(&true) {
            let j = fpair.get(k).and_then(|&fj| kb.get(fj)).copied();
            if let (Some(m), Some(p), Some(j)) = (matched.get_mut(i), pair.get_mut(i), j) {
                *m = true;
                *p = j;
            }
        }
    }
    // A match emits pending insertions after all preceding deletions.
    let size = total
        .checked_add(head)
        .and_then(|n| n.checked_add(tail))
        .ok_or(Error)?;
    allocation::reserve_vec(alloc, ops, size)?;
    allocation::resize_in(alloc, ops, ops.len() + head, Op::Keep)?;
    let mut j = 0;
    for (i, &m) in matched.iter().enumerate() {
        if m {
            let pj = pair.get(i).copied().unwrap_or(j);
            while j < pj {
                push_in(alloc, ops, Op::Ins)?;
                j += 1;
            }
            push_in(alloc, ops, Op::Keep)?;
            j += 1;
        } else {
            push_in(alloc, ops, Op::Del)?;
        }
    }
    while j < mb.len() {
        push_in(alloc, ops, Op::Ins)?;
        j += 1;
    }
    allocation::resize_in(alloc, ops, ops.len() + tail, Op::Keep)
}

#[derive(Default)]
struct Search {
    forward: Vec<isize>,
    backward: Vec<isize>,
}

/// Myers' divide and conquer: mark the lines of `a[a0..a1]` that belong to a
/// longest common subsequence with `b[b0..b1]`, and the `b` line each pairs with.
#[allow(clippy::too_many_arguments)]
fn lcs<T: PartialEq>(
    a: &[T],
    b: &[T],
    mut a0: usize,
    mut a1: usize,
    mut b0: usize,
    mut b1: usize,
    matched: &mut [bool],
    pair: &mut [usize],
    scratch: &mut Search,
    alloc: &impl Reservations,
) -> Result<(), Error> {
    let mark = |i: usize, j: usize, matched: &mut [bool], pair: &mut [usize]| {
        if let Some(m) = matched.get_mut(i) {
            *m = true;
        }
        if let Some(p) = pair.get_mut(i) {
            *p = j;
        }
    };
    while a0 < a1 && b0 < b1 && a.get(a0) == b.get(b0) {
        mark(a0, b0, matched, pair);
        a0 += 1;
        b0 += 1;
    }
    while a0 < a1 && b0 < b1 && a.get(a1 - 1) == b.get(b1 - 1) {
        mark(a1 - 1, b1 - 1, matched, pair);
        a1 -= 1;
        b1 -= 1;
    }
    if a0 == a1 || b0 == b1 {
        return Ok(());
    }
    // No snake is only possible for an empty range, excluded above; treating
    // the range as unmatched is still a valid, if longer, script.
    let Some((x, y, u, v)) = middle_snake(a, b, a0, a1, b0, b1, scratch, alloc)? else {
        return Ok(());
    };
    for k in 0..(u - x) {
        mark(x + k, y + k, matched, pair);
    }
    lcs(a, b, a0, x, b0, y, matched, pair, scratch, alloc)?;
    lcs(a, b, u, a1, v, b1, matched, pair, scratch, alloc)
}

type Snake = (usize, usize, usize, usize);
/// The middle snake of the edit graph for `a[a0..a1]` x `b[b0..b1]`: a
/// diagonal run (x,y)..(u,v) on some shortest path. Both ranges are nonempty
/// and their first and last lines differ.
#[allow(clippy::too_many_arguments)]
fn middle_snake<T: PartialEq>(
    a: &[T],
    b: &[T],
    a0: usize,
    a1: usize,
    b0: usize,
    b1: usize,
    scratch: &mut Search,
    alloc: &impl Reservations,
) -> Result<Option<Snake>, Error> {
    let n = (a1 - a0) as isize;
    let m = (b1 - b0) as isize;
    let delta = n - m;
    let odd = delta & 1 != 0;
    let max = ((n + m + 1) / 2) as usize + 1;
    let off = max as isize;
    let size = 2 * max + 2;
    let Search {
        forward: vf,
        backward: vb,
    } = scratch;
    for row in [&mut *vf, &mut *vb] {
        row.clear();
        allocation::resize_in(alloc, row, size, 0isize)?;
    }
    let at = |v: &[isize], k: isize| v.get((k + off) as usize).copied().unwrap_or(0);
    let eq = |x: isize, y: isize| a.get(a0 + x as usize) == b.get(b0 + y as usize);
    for d in 0..=(max as isize) {
        let mut k = -d;
        while k <= d {
            let mut x = if k == -d || (k != d && at(vf, k - 1) < at(vf, k + 1)) {
                at(vf, k + 1)
            } else {
                at(vf, k - 1) + 1
            };
            let mut y = x - k;
            let (sx, sy) = (x, y);
            while x < n && y < m && eq(x, y) {
                x += 1;
                y += 1;
            }
            if let Some(s) = vf.get_mut((k + off) as usize) {
                *s = x;
            }
            let kb = delta - k;
            if odd && (-(d - 1)..=(d - 1)).contains(&kb) && x + at(vb, kb) >= n {
                return Ok(Some((
                    a0 + sx as usize,
                    b0 + sy as usize,
                    a0 + x as usize,
                    b0 + y as usize,
                )));
            }
            k += 2;
        }
        let mut k = -d;
        while k <= d {
            let mut x = if k == -d || (k != d && at(vb, k - 1) < at(vb, k + 1)) {
                at(vb, k + 1)
            } else {
                at(vb, k - 1) + 1
            };
            let mut y = x - k;
            let (ex, ey) = (x, y);
            while x < n && y < m && eq(n - x - 1, m - y - 1) {
                x += 1;
                y += 1;
            }
            if let Some(s) = vb.get_mut((k + off) as usize) {
                *s = x;
            }
            let kf = delta - k;
            if !odd && (-d..=d).contains(&kf) && x + at(vf, kf) >= n {
                return Ok(Some((
                    a0 + (n - x) as usize,
                    b0 + (m - y) as usize,
                    a0 + (n - ex) as usize,
                    b0 + (m - ey) as usize,
                )));
            }
            k += 2;
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::allocation::Alloc;
    #[test]
    fn script_appends_only_when_the_workspace_fits() {
        let mut success = false;
        for n in 0..64 {
            let a = Alloc::new(n);
            let mut out = vec![Op::Keep];
            if script(
                &a,
                &[b"a", b"b", b"c", b"d"],
                &[b"c", b"d", b"a", b"b"],
                &mut out,
            )
            .is_err()
            {
                assert_eq!(out, [Op::Keep]);
                continue;
            }
            assert_eq!(out.len(), 7);
            success = true;
            break;
        }
        assert!(success);
    }
    #[test]
    fn equal_inputs_only_reserve_the_output() {
        let a = Alloc::new(1);
        let lines = [b"equal".as_slice(); 1024];
        let mut out = Vec::new();
        assert_eq!(script(&a, &lines, &lines, &mut out), Ok(()));
        assert_eq!(out, [Op::Keep; 1024]);
    }
    #[test]
    fn edit_distance_matches_dynamic_programming() {
        let a = Alloc::UNLIMITED;
        for lhs in 1..64usize {
            for rhs in 1..64usize {
                let bits = |n: usize| (0..n.ilog2()).map(|i| (n >> i) & 1).collect::<Vec<_>>();
                let (mut left, mut right) = (bits(lhs), bits(rhs));
                if left.len() + right.len() == 1 {
                    left.fill(0);
                    right.fill(0);
                }
                let mut ops = Vec::new();
                assert_eq!(edits(&a, &left, &right, (0, 0), &mut ops), Ok(()));
                let mut best = vec![0; right.len() + 1];
                for x in &left {
                    let mut diagonal = 0;
                    let mut prior = 0;
                    for (cur, y) in best.iter_mut().skip(1).zip(&right) {
                        let old = *cur;
                        *cur = if x == y { diagonal + 1 } else { old.max(prior) };
                        diagonal = old;
                        prior = *cur;
                    }
                }
                assert_eq!(
                    ops.iter().filter(|op| **op == Op::Keep).count(),
                    best.last().copied().unwrap_or_default()
                );
            }
        }
    }
}
