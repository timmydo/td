//! Horizontal measurements from a family's borrowed TrueType bytes.

use crate::metrics;
use crate::sfnt::Font;
use crate::style::{stand_in, Style};

/// An advance and the scale of the face that supplied it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Advance {
    pub units: u16,
    pub units_per_em: u16,
}

impl Advance {
    /// Advance in 1/64 device pixels.
    pub fn at(self, pixels_per_em: u16) -> u32 {
        metrics::advance(self.units, self.units_per_em, pixels_per_em)
    }
}

/// One family's supplied styles. Each lookup parses only the candidates it tries.
#[derive(Clone, Copy, Debug)]
pub struct Family<'a> {
    pub regular: &'a [u8],
    pub bold: Option<&'a [u8]>,
    pub italic: Option<&'a [u8]>,
    pub bold_italic: Option<&'a [u8]>,
}

impl<'a> Family<'a> {
    /// Bytes for this exact style, if supplied.
    pub fn bytes(self, style: Style) -> Option<&'a [u8]> {
        match style {
            Style::Regular => Some(self.regular),
            Style::Bold => self.bold,
            Style::Italic => self.italic,
            Style::BoldItalic => self.bold_italic,
        }
    }

    fn find<T>(
        self,
        style: Style,
        scalar: char,
        substitute: Option<char>,
        mut accept: impl FnMut(Style, &Font<'_>, u16) -> Option<T>,
    ) -> Option<T> {
        let resolved = style.resolve(|candidate| self.bytes(candidate).is_some());
        resolved.find_glyph(scalar, substitute, |candidate, wanted| {
            let font = Font::parse(self.bytes(candidate)?).ok()?;
            accept(candidate, &font, font.glyph(wanted)?)
        })
    }

    /// The scalar's own advance, in the style that supplies it.
    pub fn advance(self, style: Style, scalar: char) -> Option<(Style, Advance)> {
        self.find(style, scalar, None, |candidate, font, glyph| {
            Some((
                candidate,
                Advance {
                    units: font.advance(glyph)?,
                    units_per_em: font.units_per_em(),
                },
            ))
        })
    }

    /// Whether this monospace family maps the scalar or its single-cell stand-in.
    pub fn covers_cell(self, style: Style, scalar: char) -> bool {
        self.find(style, scalar, stand_in(scalar), |_, _, _| Some(()))
            .is_some()
    }

    /// The monospace grid uses the regular face's cell in every style.
    pub fn cell_advance(self) -> Option<Advance> {
        let font = Font::parse(self.regular).ok()?;
        Some(Advance {
            units: font.cell_advance()?,
            units_per_em: font.units_per_em(),
        })
    }
}
