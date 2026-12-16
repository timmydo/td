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

/// The current free space header bounds subsequent extents and bitmaps.
#[derive(Default)]
pub struct FreeSpace {
    group: Option<Span>,
}

#[derive(Debug, Eq, PartialEq)]
pub enum FreeItem {
    Info { count: u32, flags: u32 },
    Extent { group: u64 },
    Bitmap,
    Overflow,
    Outside,
    WrongSize,
    Unexpected,
}
impl FreeSpace {
    /// Emit complete runs of free sectors only after validating the item.
    pub fn visit(
        &mut self,
        key: Key,
        data: &[u8],
        mut free: impl FnMut(Span),
    ) -> crate::Result<FreeItem> {
        use crate::format::{
            get32, FREE_SPACE_BITMAP, FREE_SPACE_EXTENT, FREE_SPACE_INFO, SECTORSIZE,
        };
        let Some(end) = key.objectid.checked_add(key.offset) else {
            return Ok(FreeItem::Overflow);
        };
        match key.kind {
            FREE_SPACE_INFO => {
                let info = FreeItem::Info {
                    count: get32(data, 0)?,
                    flags: get32(data, 4)?,
                };
                self.group = Some((key.objectid, end));
                Ok(info)
            }
            FREE_SPACE_EXTENT | FREE_SPACE_BITMAP => {
                let Some((group, _)) = self.group.filter(|(s, e)| key.objectid >= *s && end <= *e)
                else {
                    return Ok(FreeItem::Outside);
                };
                if key.kind == FREE_SPACE_EXTENT {
                    free((key.objectid, end));
                    return Ok(FreeItem::Extent { group });
                }
                let sector = u64::from(SECTORSIZE);
                let bits = key.offset / sector;
                if data.len() as u64 != bits.div_ceil(8) {
                    return Ok(FreeItem::WrongSize);
                }
                let mut start = None;
                // Every boundary, including the sentinel closing the last run,
                // lies at or before the checked end of the item.
                for bit in 0..=bits {
                    let set = bit < bits
                        && data
                            .get((bit / 8) as usize)
                            .is_some_and(|b| b & (1 << (bit % 8)) != 0);
                    let at = key.objectid + bit * sector;
                    if set {
                        start.get_or_insert(at);
                    } else if let Some(first) = start.take() {
                        free((first, at));
                    }
                }
                Ok(FreeItem::Bitmap)
            }
            _ => Ok(FreeItem::Unexpected),
        }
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
    fn bitmap_runs_cross_bytes_but_never_the_declared_end() {
        use crate::format::{FREE_SPACE_BITMAP, FREE_SPACE_EXTENT, FREE_SPACE_INFO, SECTORSIZE};
        let s = u64::from(SECTORSIZE);
        let mut state = FreeSpace::default();
        let mut spans = Vec::new();
        let key = Key::new(2 * s, FREE_SPACE_BITMAP, 10 * s);
        assert_eq!(
            state.visit(key, &[], |r| spans.push(r)),
            Ok(FreeItem::Outside)
        );
        assert_eq!(
            state.visit(Key::new(s, FREE_SPACE_INFO, 11 * s), &[0; 8], |r| spans
                .push(r)),
            Ok(FreeItem::Info { count: 0, flags: 0 })
        );
        assert!(state
            .visit(Key::new(0, FREE_SPACE_INFO, 1), &[], |r| spans.push(r))
            .is_err());
        assert_eq!(
            state.visit(key, &[1], |r| spans.push(r)),
            Ok(FreeItem::WrongSize)
        );
        assert_eq!(
            state.visit(Key::new(u64::MAX, FREE_SPACE_EXTENT, 1), &[], |r| spans
                .push(r)),
            Ok(FreeItem::Overflow)
        );
        assert!(spans.is_empty());
        assert_eq!(
            state.visit(key, &[0xc3, 0xff], |r| spans.push(r)),
            Ok(FreeItem::Bitmap)
        );
        assert_eq!(spans, [(2 * s, 4 * s), (8 * s, 12 * s)]);
    }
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
