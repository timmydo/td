//! Integer measurements for text layout in device pixels.

use crate::sfnt::Font;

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

/// Ascender and descender of a parsed face in its own font units.
#[derive(Clone, Copy, Debug)]
pub struct Vertical {
    ascender: i16,
    descender: i16,
    units_per_em: u16,
}

impl From<&Font<'_>> for Vertical {
    fn from(font: &Font<'_>) -> Self {
        Self {
            ascender: font.ascender(),
            descender: font.descender(),
            units_per_em: font.units_per_em(),
        }
    }
}

/// A line's height and baseline below its top, in device pixels.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LineBox {
    pub height: u32,
    pub baseline: u32,
}

impl LineBox {
    /// Combine each face's ascent and descent at the requested device size.
    /// Take their maxima separately in subpixels before rounding the line.
    /// An empty set of faces has no line box.
    pub fn from_faces(
        faces: impl IntoIterator<Item = Vertical>,
        pixels_per_em: u16,
    ) -> Option<Self> {
        let (ascent, descent) = faces
            .into_iter()
            .map(|face| {
                let units = |v: i32| subpixels(v, face.units_per_em, pixels_per_em).max(0) as u64;
                (
                    units(i32::from(face.ascender)),
                    units(-i32::from(face.descender)),
                )
            })
            .reduce(|(a, d), (b, e)| (a.max(b), d.max(e)))?;
        Some(Self {
            height: pixels(ascent + descent).max(1),
            baseline: pixels(ascent),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_combines_ascent_and_descent_before_rounding_to_pixels() {
        let a = Vertical {
            ascender: 7,
            descender: -1,
            units_per_em: 16,
        };
        let b = Vertical {
            ascender: 3,
            descender: -14,
            units_per_em: 32,
        };
        let deepest = Vertical {
            ascender: 0,
            descender: i16::MIN,
            units_per_em: 16,
        };
        assert_eq!(
            LineBox::from_faces([deepest], 16),
            Some(LineBox {
                height: 32768,
                baseline: 0
            })
        );
        assert_eq!(LineBox::from_faces([], 10), None);
        assert_eq!(
            LineBox::from_faces([a, b], 10),
            Some(LineBox {
                height: 9,
                baseline: 4
            })
        );
        assert_eq!(
            LineBox::from_faces([a], 0),
            Some(LineBox {
                height: 1,
                baseline: 0
            })
        );
    }

    #[test]
    fn half_subpixels_round_up_and_long_pens_saturate() {
        assert_eq!(subpixels(1, 128, 1), 1);
        assert_eq!(subpixels(-1, 128, 1), 0);
        assert_eq!(subpixels(-3, 128, 1), -1);
        assert_eq!(advance(u16::MAX, 1, u16::MAX), u32::MAX);
        assert_eq!((pixels(31), pixels(32), pixels(u64::MAX)), (0, 1, u32::MAX));
    }
}
