//! Integer measurements for text layout in device pixels.

/// Subpixels per device pixel.
pub const UNIT: u32 = 64;

/// Scale a signed font measurement to subpixels, rounding halfway toward
/// positive infinity. A zero units-per-em value uses a denominator of one.
pub fn subpixels(units: i32, units_per_em: u16, pixels_per_em: u16) -> i64 {
    let scaled = i64::from(units) * i64::from(pixels_per_em) * i64::from(UNIT);
    let denominator = i64::from(units_per_em.max(1));
    (scaled + denominator / 2).div_euclid(denominator)
}

/// Scale a horizontal advance to subpixels, saturating at the layout limit.
pub fn advance(units: u16, units_per_em: u16, pixels_per_em: u16) -> u32 {
    u32::try_from(subpixels(i32::from(units), units_per_em, pixels_per_em)).unwrap_or(u32::MAX)
}

/// Round an accumulated subpixel pen position to the nearest device pixel.
pub fn pixels(subpixels: u64) -> u32 {
    u32::try_from(subpixels.saturating_add(u64::from(UNIT / 2)) / u64::from(UNIT))
        .unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn half_subpixels_round_up_and_long_pens_saturate() {
        assert_eq!(subpixels(1, 128, 1), 1);
        assert_eq!(subpixels(-1, 128, 1), 0);
        assert_eq!(subpixels(-3, 128, 1), -1);
        assert_eq!(advance(u16::MAX, 1, u16::MAX), u32::MAX);
        assert_eq!((pixels(31), pixels(32), pixels(u64::MAX)), (0, 1, u32::MAX));
    }
}
