//! Posting blocks (DESIGN.md §14): a block's numbers decoded into a
//! caller's `u32` slice, and the intersection of sorted, distinct
//! number arrays a search runs over blocks it holds.
//!
//! Lengths within 6x of each other merge: one pass, its step decided by
//! comparisons turned into increments rather than branches. Past that the
//! shorter side gallops through the longer: an exponential probe from
//! where the last search ended, then a binary search in the bracket.

/// Numbers a posting block holds at most.
pub(crate) const BLOCK: usize = 960;
/// A length ratio past which an intersection gallops: where the two
/// cost the same (DESIGN.md §20).
const MERGE_RATIO: usize = 6;
/// A ratio of a list's count to the rarest's past which a search brings
/// the list to its window by a reverse cursor, not block by block.
pub(crate) const GALLOP_RATIO: usize = 16;

/// Decode the big-endian `u32`s of `bytes` into `out`; the count, or
/// `None` if `bytes` is not whole numbers or `out` too short.
pub(crate) fn decode(bytes: &[u8], out: &mut [u32]) -> Option<usize> {
    let (chunks, rest) = bytes.as_chunks::<4>();
    if !rest.is_empty() || chunks.len() > out.len() {
        return None;
    }
    for (d, c) in out.iter_mut().zip(chunks) {
        *d = u32::from_be_bytes(*c);
    }
    Some(chunks.len())
}

/// Encode `nums` big endian into `out`; the bytes written.
pub(crate) fn encode(nums: &[u32], out: &mut [u8]) -> Option<usize> {
    let n = nums.len().checked_mul(4)?;
    let dst = out.get_mut(..n)?;
    for (d, x) in dst.as_chunks_mut::<4>().0.iter_mut().zip(nums) {
        *d = x.to_be_bytes();
    }
    Some(n)
}

/// The first index of `s` at or past `from` whose number is at least
/// `x`, found by doubling steps from `from` and then bisecting.
pub(crate) fn seek(s: &[u32], from: usize, x: u32) -> usize {
    let mut lo = from;
    let mut step = 1usize;
    let mut hi = from;
    while s.get(hi).is_some_and(|&y| y < x) {
        lo = hi + 1;
        hi = hi.saturating_add(step);
        step = step.saturating_mul(2);
    }
    let hi = hi.min(s.len());
    lo + s.get(lo..hi).map_or(0, |b| b.partition_point(|&y| y < x))
}

/// `a[..n] ∩ b` into `a`'s prefix; its length. Both sorted, distinct.
pub(crate) fn intersect(a: &mut [u32], n: usize, b: &[u32]) -> usize {
    let n = n.min(a.len());
    if n.saturating_mul(MERGE_RATIO) < b.len() {
        gallop_short(a, n, b)
    } else if b.len().saturating_mul(MERGE_RATIO) < n {
        gallop_long(a, n, b)
    } else {
        merge(a, n, b)
    }
}

/// The branch-free merge: every step writes `a`'s number and keeps it
/// only when `b` has it too. `k` never passes `i`, so writing behind
/// the read never clobbers an unread number.
pub(crate) fn merge(a: &mut [u32], n: usize, b: &[u32]) -> usize {
    let (mut i, mut j, mut k) = (0usize, 0usize, 0usize);
    while i < n {
        let (Some(&x), Some(&y)) = (a.get(i), b.get(j)) else {
            break;
        };
        if let Some(o) = a.get_mut(k) {
            *o = x;
        }
        k += usize::from(x == y);
        i += usize::from(x <= y);
        j += usize::from(y <= x);
    }
    k
}

/// `a` much shorter: each of its numbers sought in `b`.
pub(crate) fn gallop_short(a: &mut [u32], n: usize, b: &[u32]) -> usize {
    let (mut j, mut k) = (0usize, 0usize);
    for i in 0..n {
        let Some(&x) = a.get(i) else { break };
        j = seek(b, j, x);
        if b.get(j) == Some(&x) {
            if let Some(o) = a.get_mut(k) {
                *o = x;
            }
            k += 1;
        }
    }
    k
}

/// `b` much shorter: each of its numbers sought in `a[..n]`, written to
/// `a`'s prefix behind the search.
fn gallop_long(a: &mut [u32], n: usize, b: &[u32]) -> usize {
    let (mut i, mut k) = (0usize, 0usize);
    for &y in b {
        let Some(s) = a.get(..n) else { break };
        i = seek(s, i, y);
        if i >= n {
            break;
        }
        if s.get(i) == Some(&y) {
            if let Some(o) = a.get_mut(k) {
                *o = y;
            }
            k += 1;
            i += 1;
        }
    }
    k
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    fn naive(a: &[u32], b: &[u32]) -> Vec<u32> {
        a.iter().copied().filter(|x| b.contains(x)).collect()
    }

    fn lcg(seed: &mut u64) -> u64 {
        *seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        *seed >> 33
    }

    fn sorted(seed: &mut u64, n: usize, spread: u64) -> Vec<u32> {
        let mut v: Vec<u32> = (0..n).map(|_| (lcg(seed) % spread) as u32).collect();
        v.sort_unstable();
        v.dedup();
        v
    }

    #[test]
    fn every_path_agrees_with_a_naive_intersection() {
        let mut seed = 7u64;
        for round in 0..400 {
            let (na, nb) = match round % 4 {
                0 => (50, 60),
                1 => (5, 900),
                2 => (900, 5),
                _ => (lcg(&mut seed) as usize % 300, lcg(&mut seed) as usize % 300),
            };
            let a = sorted(&mut seed, na, 2_000);
            let b = sorted(&mut seed, nb, 2_000);
            let want = naive(&a, &b);
            for f in [merge, gallop_short, gallop_long, intersect] {
                let mut x = a.clone();
                let k = f(&mut x, a.len(), &b);
                assert_eq!(&x[..k], &want[..], "{round}");
            }
        }
        // Edges: empty sides, one number, every number.
        for (a, b) in [
            (vec![], vec![1, 2]),
            (vec![1, 2], vec![]),
            (vec![3], vec![3]),
            (vec![1, 2, 3], vec![1, 2, 3]),
            (vec![u32::MAX], vec![0, u32::MAX]),
        ] {
            let mut x = a.clone();
            let k = intersect(&mut x, a.len(), &b);
            assert_eq!(&x[..k], &naive(&a, &b)[..]);
        }
    }

    #[test]
    fn seek_finds_the_first_at_or_past() {
        let s: Vec<u32> = (0..100).map(|x| x * 3).collect();
        for from in [0, 5, 50, 99, 100] {
            for x in 0..310 {
                let want = (from..s.len()).find(|&i| s[i] >= x).unwrap_or(s.len());
                assert_eq!(seek(&s, from, x), want, "{from} {x}");
            }
        }
    }

    #[test]
    fn blocks_round_trip() {
        let nums = [1u32, 960, u32::MAX];
        let mut bytes = [0u8; 12];
        assert_eq!(encode(&nums, &mut bytes), Some(12));
        let mut out = [0u32; 3];
        assert_eq!(decode(&bytes, &mut out), Some(3));
        assert_eq!(out, nums);
        assert_eq!(decode(&bytes[..11], &mut out), None);
        assert_eq!(decode(&bytes, &mut out[..2]), None);
        assert_eq!(encode(&nums, &mut bytes[..8]), None);
    }

    /// Intersection over 100,000-number lists, block by block as a
    /// search runs it: `cargo test --release -- --ignored --nocapture
    /// intersection_speed`.
    #[test]
    #[ignore]
    fn intersection_speed() {
        let mut seed = 11u64;
        let n = 100_000usize;
        for (name, spread_a, spread_b, na) in [
            ("equal density", 400_000u64, 400_000u64, n),
            ("dense pair", 120_000, 120_000, n),
            ("1:16", 6_400_000, 400_000, n / 16),
            ("1:100", 40_000_000, 400_000, n / 100),
        ] {
            let a = sorted(&mut seed, na, spread_a.max(1));
            let b = sorted(&mut seed, n, spread_b.max(1));
            let want = {
                let set: std::collections::BTreeSet<u32> = b.iter().copied().collect();
                a.iter().filter(|x| set.contains(x)).count()
            };
            let mut buf = vec![0u32; BLOCK];
            let reps = 50;
            let mut best = [u128::MAX; 3];
            let mut found = 0usize;
            for rep in 0..reps {
                for (slot, f) in [merge, gallop_short, intersect].into_iter().enumerate() {
                    let t = std::time::Instant::now();
                    let mut total = 0usize;
                    // a's blocks against the part of b their range holds.
                    for chunk in a.chunks(BLOCK) {
                        let (lo, hi) = (chunk[0], chunk[chunk.len() - 1]);
                        let from = b.partition_point(|&y| y < lo);
                        let to = b.partition_point(|&y| y <= hi);
                        buf[..chunk.len()].copy_from_slice(chunk);
                        total += f(&mut buf, chunk.len(), &b[from..to]);
                    }
                    best[slot] = best[slot].min(t.elapsed().as_nanos());
                    if rep == 0 && slot == 2 {
                        found = total;
                    }
                    assert_eq!(total, want);
                }
            }
            println!(
                "td-db-intersect {name}: |a| {} |b| {} common {found}: merge {} us, gallop {} us, chosen {} us",
                a.len(),
                b.len(),
                best[0] / 1000,
                best[1] / 1000,
                best[2] / 1000
            );
        }
    }
}
