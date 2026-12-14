//! Pinned face loading policy. Callers resolve locations and read bytes.
use crate::atlas::Style;
use crate::face::{Face, Sizing};
use crate::sfnt::Error;
use crate::typeface::Typeface;
use td_std::{string::String, vec::Vec};

/// Read one complete family in the order both prose and cell faces take.
pub fn read_styles<E>(
    mut read: impl FnMut(Style) -> Result<Vec<u8>, E>,
) -> Result<[Vec<u8>; 4], E> {
    Ok([
        read(Style::Regular)?,
        read(Style::Bold)?,
        read(Style::Italic)?,
        read(Style::BoldItalic)?,
    ])
}

/// Which step refused one of its two styles.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Pair {
    Upright,
    Slanted,
}

impl Pair {
    pub fn styles(self) -> [Style; 2] {
        match self {
            Self::Upright => [Style::Regular, Style::Bold],
            Self::Slanted => [Style::Italic, Style::BoldItalic],
        }
    }
}

/// Fit all four styles to the widget grid or refuse the whole face.
pub fn styled(
    [regular, bold, italic, bold_italic]: [Vec<u8>; 4],
) -> Result<Typeface, (Pair, Error)> {
    Typeface::new(regular, Some(bold))
        .map_err(|why| (Pair::Upright, why))?
        .with_slant(Some(italic), Some(bold_italic))
        .map_err(|why| (Pair::Slanted, why))
}

/// Fit all four styles at the terminal's chosen sizing.
pub fn terminal(
    [regular, bold, italic, bold_italic]: [Vec<u8>; 4],
    sizing: Sizing,
) -> Result<Face, (Pair, Error)> {
    Face::with_sizing(regular.into(), Some(bold.into()), sizing)
        .map_err(|why| (Pair::Upright, why))?
        .with_slant(Some(italic.into()), Some(bold_italic.into()))
        .map_err(|why| (Pair::Slanted, why))
}

/// Keep the bitmap choice entirely lazy, including directory discovery.
/// A storage refusal reports a static reason without allocating again.
pub fn load<T>(
    wanted: bool,
    read: impl FnOnce() -> Result<T, String>,
    report: impl FnOnce(&str),
) -> Option<T> {
    if !wanted {
        return None;
    }
    match read() {
        Ok(face) => Some(face),
        Err(why) => {
            report(if why.is_empty() {
                "font storage refused"
            } else {
                &why
            });
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_in_style_order_until_the_first_failure() {
        use Style::*;
        let mut seen = Vec::new();
        let result = read_styles(|style| {
            seen.push(style);
            if style == Italic {
                Err(style)
            } else {
                Ok(Vec::new())
            }
        });
        assert_eq!(seen, [Regular, Bold, Italic]);
        assert_eq!(result, Err(Italic));
        let mut seen = Vec::new();
        let result = read_styles(|style| {
            seen.push(style);
            Ok::<_, ()>(vec![seen.len() as u8])
        });
        assert_eq!(seen, [Regular, Bold, Italic, BoldItalic]);
        assert_eq!(result, Ok([vec![1], vec![2], vec![3], vec![4]]));
    }

    #[test]
    fn both_fits_name_the_refused_pair() {
        use crate::test_fonts::{encoded, Glyph};
        for pair in [Pair::Upright, Pair::Slanted] {
            for bad in pair.styles() {
                let styles = || {
                    let Ok(bytes) = read_styles(|style| {
                        Ok::<_, core::convert::Infallible>(if style == bad {
                            Vec::new()
                        } else {
                            encoded(&[('0', Glyph::Empty, 500)], 800, -200)
                        })
                    });
                    bytes
                };
                assert!(matches!(styled(styles()), Err((step, _)) if step == pair));
                assert!(
                    matches!(terminal(styles(), Sizing::PixelsPerEm(16.0)), Err((step, _)) if step == pair)
                );
            }
        }
    }

    #[test]
    fn bitmap_skips_discovery_and_failures_report_once() {
        let mut reads = 0;
        let mut notes = Vec::new();
        for (wanted, result, expected) in [
            (false, Err("disabled"), None),
            (true, Ok(7), Some(7)),
            (true, Err("missing"), None),
            (true, Err(""), None),
        ] {
            assert_eq!(
                load(
                    wanted,
                    || {
                        reads += 1;
                        result.map_err(String::from)
                    },
                    |why| notes.push(why.to_owned())
                ),
                expected
            );
        }
        assert_eq!(reads, 3);
        assert_eq!(notes, ["missing", "font storage refused"]);
    }
}
