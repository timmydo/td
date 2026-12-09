/// Single-cell status marks and spinner frames TUIs print that the pinned
/// Unifont lacks -- it draws them 16 pixels wide, which the single-width
/// import drops -- each with a glyph of like shape drawn in place of the
/// replacement box. JetBrains Mono Nerd Font was probed to lack the keys
/// too and to carry every value.
pub const STAND_INS: &[(char, char)] = &[
    ('\u{23f4}', '\u{25c2}'), // ⏴ ◂
    ('\u{23f5}', '\u{25b8}'), // ⏵ ▸
    ('\u{23f6}', '\u{25b4}'), // ⏶ ▴
    ('\u{23f7}', '\u{25be}'), // ⏷ ▾
    ('\u{23f8}', '\u{2016}'), // ⏸ ‖
    ('\u{23f9}', '\u{25a0}'), // ⏹ ■
    ('\u{23fa}', '\u{25cf}'), // ⏺ ●
    ('\u{2714}', '\u{2713}'), // ✔ ✓
    ('\u{2718}', '\u{2717}'), // ✘ ✗
    // Spinner frames: neighbours in the cycle stay distinct.
    ('\u{2722}', '+'),        // ✢
    ('\u{2733}', '*'),        // ✳
    ('\u{2736}', '\u{22c6}'), // ✶ ⋆
    ('\u{273b}', '*'),        // ✻
    ('\u{273d}', '\u{229b}'), // ✽ ⊛
];

/// The scalar drawn in place of one a face lacks, if it has a stand-in.
pub fn stand_in(scalar: char) -> Option<char> {
    STAND_INS
        .iter()
        .find(|&&(missing, _)| missing == scalar)
        .map(|&(_, drawn)| drawn)
}

/// Which of a face's styles a glyph is drawn from.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum Style {
    Regular,
    Bold,
    Italic,
    BoldItalic,
}

impl Style {
    pub fn from_flags(bold: bool, italic: bool) -> Self {
        match (bold, italic) {
            (true, true) => Self::BoldItalic,
            (false, true) => Self::Italic,
            (true, false) => Self::Bold,
            (false, false) => Self::Regular,
        }
    }

    /// Choose among the optional styles. A family always has a regular face.
    pub fn resolve(self, mut has: impl FnMut(Self) -> bool) -> Self {
        let choices: &[Self] = match self {
            Self::BoldItalic => &[Self::BoldItalic, Self::Italic, Self::Bold],
            Self::Italic => &[Self::Italic],
            Self::Bold => &[Self::Bold],
            Self::Regular => &[],
        };
        choices
            .iter()
            .copied()
            .find(|style| has(*style))
            .unwrap_or(Self::Regular)
    }

    /// Try a scalar in the resolved style and regular before its stand-in.
    /// The caller accepts a candidate by returning its measurement or drawing result.
    pub fn find_glyph<T>(
        self,
        scalar: char,
        stand_in: Option<char>,
        mut lookup: impl FnMut(Self, char) -> Option<T>,
    ) -> Option<T> {
        for wanted in [Some(scalar), stand_in].into_iter().flatten() {
            if self != Self::Regular {
                if let Some(hit) = lookup(self, wanted) {
                    return Some(hit);
                }
            }
            if let Some(hit) = lookup(Self::Regular, wanted) {
                return Some(hit);
            }
        }
        None
    }
}
