//! Damage over a raster that may still hold its previous frame.

use core::ops::Range;
use td_std::vec::Vec;

/// More bands collapse to one spanning the first changed row to the last.
pub const DAMAGE_BANDS: usize = 32;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Changed {
    All,
    Rows(Vec<Range<usize>>),
}

impl Changed {
    /// Return None for a full repaint. Otherwise clip, sort and merge
    /// touching ranges in the painter's storage. An empty list means
    /// the previous frame is unchanged.
    pub fn into_bands(self, height: usize, held: bool) -> Option<Vec<Range<usize>>> {
        let Self::Rows(mut bands) = self else {
            return None;
        };
        if !held {
            return None;
        }
        for band in &mut bands {
            band.end = band.end.min(height);
        }
        bands.retain(|band| band.start < band.end);
        bands.sort_unstable_by_key(|band| band.start);
        bands.dedup_by(|later, earlier| {
            if later.start > earlier.end {
                return false;
            }
            earlier.end = earlier.end.max(later.end);
            true
        });
        if bands.len() > DAMAGE_BANDS {
            let end = bands.last()?.end;
            bands.truncate(1);
            bands.first_mut()?.end = end;
        }
        Some(bands)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn damage_is_clipped_sorted_merged_and_bounded_in_place() {
        let bands = vec![6..9, 0..2, 2..3, 4..4, 12..20, 6..7, 8..usize::MAX];
        let storage = bands.as_ptr();
        let merged = Changed::Rows(bands)
            .into_bands(10, true)
            .unwrap_or_default();
        assert_eq!(storage, merged.as_ptr());
        assert_eq!(merged, [0..3, 6..10]);
        let many = |n: usize| (0..n).map(|i| 2 * i..2 * i + 1).collect::<Vec<_>>();
        assert_eq!(
            Changed::Rows(many(DAMAGE_BANDS)).into_bands(1000, true),
            Some(many(DAMAGE_BANDS))
        );
        assert_eq!(
            Changed::Rows(many(DAMAGE_BANDS + 1)).into_bands(1000, true),
            Some(core::iter::once(0..2 * DAMAGE_BANDS + 1).collect())
        );
        assert_eq!(
            Changed::Rows(vec![3..3, 10..12]).into_bands(10, true),
            Some(Vec::new())
        );
        assert_eq!(Changed::Rows(Vec::new()).into_bands(10, false), None);
        assert_eq!(Changed::All.into_bands(10, true), None);
    }

    #[test]
    fn merging_preserves_exact_coverage_for_every_small_pair() {
        for a in 0..=6 {
            for b in 0..=6 {
                for c in 0..=6 {
                    for d in 0..=6 {
                        let bands = Changed::Rows(vec![a..b, c..d])
                            .into_bands(5, true)
                            .unwrap_or_default();
                        for row in 0..=6 {
                            assert_eq!(
                                bands.iter().any(|band| band.contains(&row)),
                                row < 5 && ((a..b).contains(&row) || (c..d).contains(&row))
                            );
                        }
                    }
                }
            }
        }
    }
}
