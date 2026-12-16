//! Canonical half-open byte ranges for checking allocation and free space.
use crate::format::{get64, Key, DEV_EXTENT, PERSISTENT_ITEM};
use td_std::prelude::*;

/// Physical start, length and the logical chunk owning the stripe.
pub type DeviceExtent = (u64, u64, u64);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DeviceIssue {
    Invalid(Key),
    Unexpected(Key),
    Overlap(u64, u64),
    Stripes,
    Used { recorded: u64, actual: u64 },
    PastEnd,
    Reserved,
}

pub fn device_extent(key: Key, data: &[u8]) -> Result<Option<DeviceExtent>, DeviceIssue> {
    match key.kind {
        DEV_EXTENT => match (get64(data, 16), get64(data, 24)) {
            (Ok(chunk), Ok(len)) if key.objectid == 1 => Ok(Some((key.offset, len, chunk))),
            _ => Err(DeviceIssue::Invalid(key)),
        },
        PERSISTENT_ITEM => Ok(None),
        _ => Err(DeviceIssue::Unexpected(key)),
    }
}

/// Match the two multisets in place and report all independent inconsistencies.
pub fn check_device(
    extents: &mut [DeviceExtent],
    stripes: &mut [DeviceExtent],
    recorded: u64,
    total: u64,
    mut issue: impl FnMut(DeviceIssue),
) {
    extents.sort_unstable();
    stripes.sort_unstable();
    for pair in extents.windows(2) {
        if let [a, b] = pair {
            if a.0.saturating_add(a.1) > b.0 {
                issue(DeviceIssue::Overlap(a.0, b.0));
            }
        }
    }
    if stripes != extents {
        issue(DeviceIssue::Stripes);
    }
    let actual = extents
        .iter()
        .fold(0u64, |n, (_, len, _)| n.saturating_add(*len));
    if recorded != actual {
        issue(DeviceIssue::Used { recorded, actual });
    }
    if extents
        .iter()
        .any(|(start, len, _)| start.checked_add(*len).is_none_or(|end| end > total))
    {
        issue(DeviceIssue::PastEnd);
    }
    if extents
        .iter()
        .any(|(start, _, _)| *start < crate::layout::RESERVED)
    {
        issue(DeviceIssue::Reserved);
    }
}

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
    #[test]
    fn device_extents_preserve_multiplicity_and_report_independent_failures() {
        use DeviceIssue::*;
        let s = crate::layout::RESERVED;
        let key = Key::new(1, DEV_EXTENT, s);
        let data = crate::format::dev_extent(99, 4, &[0; 16]);
        assert_eq!(device_extent(key, &data), Ok(Some((s, 4, 99))));
        assert_eq!(device_extent(key, &[]), Err(Invalid(key)));
        assert_eq!(
            device_extent(Key::new(1, PERSISTENT_ITEM, 1), &[]),
            Ok(None)
        );
        let mut found = Vec::new();
        check_device(
            &mut [(s + 4, 4, 99), (s, 4, 99)],
            &mut [(s, 4, 99), (s + 4, 4, 99)],
            8,
            s + 8,
            |e| found.push(e),
        );
        assert!(found.is_empty());
        check_device(
            &mut [(s, 4, 99)],
            &mut [(s, 4, 99), (s, 4, 99)],
            4,
            s + 4,
            |e| found.push(e),
        );
        assert_eq!(found, [Stripes]);
        found.clear();
        check_device(
            &mut [(s, 4, 99), (0, s + 1, 42), (u64::MAX, 1, 99)],
            &mut [],
            4,
            u64::MAX,
            |e| found.push(e),
        );
        assert_eq!(
            found,
            [
                Overlap(0, s),
                Stripes,
                Used {
                    recorded: 4,
                    actual: s + 6
                },
                PastEnd,
                Reserved
            ]
        );
    }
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
