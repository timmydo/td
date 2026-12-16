//! Canonical half-open byte ranges for checking allocation and free space.
use td_std::prelude::*;

type Span = (u64, u64);

#[derive(Debug, Default, Eq, PartialEq)]
pub struct Ranges(Vec<Span>);

impl From<Vec<Span>> for Ranges {
    fn from(mut ranges: Vec<Span>) -> Self {
        ranges.retain(|(start, end)| start < end);
        ranges.sort_unstable();
        ranges.dedup_by(|next, prev| {
            if next.0 > prev.1 {
                return false;
            }
            prev.1 = prev.1.max(next.1);
            true
        });
        Self(ranges)
    }
}
impl Ranges {
    pub fn spans(&self) -> impl Iterator<Item = Span> + '_ {
        self.0.iter().copied()
    }

    pub fn covers(&self, start: u64, end: u64) -> bool {
        let i = self.0.partition_point(|&(_, b)| b <= start);
        start >= end || self.0.get(i).is_some_and(|&(a, b)| a <= start && end <= b)
    }

    pub fn used(&self, start: u64, len: u64) -> u64 {
        let end = start.saturating_add(len);
        let i = self.0.partition_point(|&(_, b)| b <= start);
        self.0
            .get(i..)
            .unwrap_or_default()
            .iter()
            .take_while(|(a, _)| *a < end)
            .map(|&(a, b)| b.min(end).saturating_sub(a.max(start)))
            .fold(0, u64::saturating_add)
    }

    /// Return the first missing and first extra free ranges outside the exceptions.
    pub fn check_free(
        &self,
        allocated: &Self,
        free: &Self,
        excused: &Self,
    ) -> (Option<Span>, Option<Span>) {
        let expected = || minus(self.spans(), allocated.spans());
        let missing = minus(minus(expected(), free.spans()), excused.spans()).next();
        let extra = minus(minus(free.spans(), expected()), excused.spans()).next();
        (missing, extra)
    }
}

/// Both inputs have already been merged. A cut can span several source ranges.
fn minus(
    mut ranges: impl Iterator<Item = Span>,
    cuts: impl Iterator<Item = Span>,
) -> impl Iterator<Item = Span> {
    let mut cuts = cuts.peekable();
    let mut rest = None;
    core::iter::from_fn(move || loop {
        let (start, end) = rest.take().or_else(|| ranges.next())?;
        while cuts.peek().is_some_and(|&(_, b)| b <= start) {
            cuts.next();
        }
        let Some(&(a, b)) = cuts.peek() else {
            return Some((start, end));
        };
        if a >= end {
            return Some((start, end));
        }
        if b < end {
            rest = Some((b, end));
        }
        if a > start {
            return Some((start, a));
        }
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    fn ranges(mask: u64) -> Ranges {
        let bits: Vec<_> = (0..6)
            .rev()
            .filter(|i| mask & (1 << i) != 0)
            .map(|i| (i, i + 1))
            .collect();
        Ranges::from(bits)
    }
    #[test]
    fn difference_agrees_with_all_six_bit_sets() {
        for left in 0..64 {
            let a = ranges(left);
            for right in 0..64 {
                let b = ranges(right);
                assert!(minus(a.spans(), b.spans()).eq(ranges(left & !right).spans()));
            }
        }
    }
    #[test]
    fn accounting_merges_overlaps_and_ignores_empty_intervals() {
        let group = Ranges::from(vec![(7, 10), (2, 6), (5, 7), (99, 1), (4, 4)]);
        assert!(group.covers(2, 10));
        assert!(!group.covers(2, 11));
        assert_eq!(group.used(3, u64::MAX), 7);
        let allocated = Ranges::from(vec![(4, 7)]);
        let free = Ranges::from(vec![(3, 5), (8, 10)]);
        let excused = Ranges::from(vec![(2, 3)]);
        assert_eq!(
            group.check_free(&allocated, &free, &excused),
            (Some((7, 8)), Some((4, 5)))
        );
    }
}
