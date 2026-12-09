//! Horizontal measurements from a family's borrowed TrueType bytes.

use crate::metrics::{self, InkBounds, LineBox, Reach, Vertical};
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

/// A monospace family paired with its regular cell advance.
#[derive(Clone, Copy, Debug)]
pub struct Monospace<'a> {
    pub family: Family<'a>,
    pub cell: Advance,
}

impl<'a> Monospace<'a> {
    pub fn new(family: Family<'a>) -> Option<Self> {
        Some(Self {
            family,
            cell: family.cell_advance()?,
        })
    }
}

/// The outline advance or fixed-width fallback used for one scalar.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Measured {
    Family { style: Style, advance: Advance },
    Mono(Advance),
    Bitmap,
}

impl Measured {
    /// Measure with a proportional family, its optional monospace fallback
    /// and finally the bitmap cell. Pass no proportional family for mono text.
    pub fn lookup(
        family: Option<Family<'_>>,
        mono: Option<Monospace<'_>>,
        style: Style,
        scalar: char,
    ) -> Self {
        if let Some((style, advance)) = family.and_then(|face| face.advance(style, scalar)) {
            Self::Family { style, advance }
        } else if let Some(mono) = mono.filter(|mono| mono.family.covers_cell(style, scalar)) {
            Self::Mono(mono.cell)
        } else {
            Self::Bitmap
        }
    }

    /// Advance in subpixels at this size, using the supplied bitmap cell width.
    pub fn at(self, pixels_per_em: u16, bitmap_cell: u32) -> u32 {
        match self {
            Self::Family { advance, .. } => advance.at(pixels_per_em),
            Self::Mono(cell) => cell.at(pixels_per_em),
            Self::Bitmap => bitmap_cell,
        }
    }
}

/// The regular proportional faces set the line. Every supplied style can
/// extend ink beyond it, including the monospace fallback.
#[derive(Clone, Debug, Default)]
pub struct FamilyLines {
    regular: [Option<Vertical>; 2],
    ink: [[Option<InkBounds>; 4]; 3],
}

impl FamilyLines {
    pub fn new(sans: Family<'_>, serif: Family<'_>, mono: Option<Family<'_>>) -> Self {
        let read = |family: Option<Family<'_>>| {
            let regular = family.and_then(|f| Font::parse(f.regular).ok());
            let bounds = |style| {
                let font = Font::parse(family?.bytes(style)?).ok()?;
                Some(InkBounds::from(&font))
            };
            (
                regular.as_ref().map(Vertical::from),
                [
                    regular.as_ref().map(InkBounds::from),
                    bounds(Style::Bold),
                    bounds(Style::Italic),
                    bounds(Style::BoldItalic),
                ],
            )
        };
        let [(sans, sans_ink), (serif, serif_ink), (_, mono_ink)] =
            [Some(sans), Some(serif), mono].map(read);
        Self {
            regular: [sans, serif],
            ink: [sans_ink, serif_ink, mono_ink],
        }
    }

    /// No proportional line when neither regular face is available.
    pub fn line_at(&self, pixels: u16) -> Option<LineBox> {
        LineBox::from_faces(self.regular.into_iter().flatten(), pixels)
    }

    pub fn ink_reach(&self, line: LineBox, pixels: u16, bitmap: LineBox) -> Reach {
        line.ink_reach(self.ink.iter().flatten().flatten().copied(), pixels, bitmap)
    }
}
