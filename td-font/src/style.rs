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
