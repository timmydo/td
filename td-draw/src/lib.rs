//! Clipped drawing commands shared by scene producers and the UI raster.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

mod buffer;
pub mod cells;
mod damage;
pub mod hint;
pub mod links;
pub mod palette;
pub mod pointer;
pub mod prose;
pub mod readback;
mod repaint;
mod runs;
mod scrollbar;
mod surface;
pub use buffer::{FrameScratch, XrgbBuffer};
pub use damage::{Changed, DAMAGE_BANDS};
pub use repaint::{PaintError, Painted, Repaint, UpdateError};
pub use runs::{hint_run, text_run};
pub use scrollbar::Scrollbar;
pub use surface::{Surface, MAX_AXIS, MAX_FRAME_BYTES};

use td_font::prose::{Scale, Size};
use td_font::style::Style;
use td_pixels::Fitted;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Weight {
    Regular,
    Medium,
}

pub use td_font::prose::TextFamily;

/// Transparent glyph paint; the caller supplies the already-painted background.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GlyphStyle {
    pub ink: u32,
    pub background: u32,
    pub weight: Weight,
    /// The outline face's style it draws in, as the face has it
    /// (`Face::style`). The bitmap face draws a bold one with the column
    /// right of each lit one lit too and an italic one with its top half a
    /// pixel right, as td-term's bitmap cells do.
    pub font_style: Style,
    /// The faces it draws from: `Cell` unless a prose consumer names one.
    pub family: TextFamily,
    /// A prose glyph's size, the prose size unless a consumer names
    /// another; a `Cell` glyph, and any without the prose faces, is the
    /// cell's whatever it says.
    pub size: Size,
}

impl GlyphStyle {
    /// `ink` over `background` at the bitmap face's body weight, in the
    /// regular font style, on the cell.
    pub fn medium(ink: u32, background: u32) -> Self {
        Self {
            ink,
            background,
            weight: Weight::Medium,
            font_style: Style::Regular,
            family: TextFamily::Cell,
            size: Size::DEFAULT,
        }
    }

    /// `medium` at the regular weight, which has no fringe.
    pub fn regular(ink: u32, background: u32) -> Self {
        Self {
            weight: Weight::Regular,
            ..Self::medium(ink, background)
        }
    }

    /// This style, bold.
    pub fn bold(self) -> Self {
        let font_style = match self.font_style {
            Style::Italic | Style::BoldItalic => Style::BoldItalic,
            Style::Regular | Style::Bold => Style::Bold,
        };
        Self { font_style, ..self }
    }

    /// This style, italic.
    pub fn italic(self) -> Self {
        let font_style = match self.font_style {
            Style::Bold | Style::BoldItalic => Style::BoldItalic,
            Style::Regular | Style::Italic => Style::Italic,
        };
        Self { font_style, ..self }
    }

    /// This style, drawn from `family`'s faces.
    pub fn with_family(self, family: TextFamily) -> Self {
        Self { family, ..self }
    }

    /// This style at `size`, when it is prose.
    pub fn with_size(self, size: Size) -> Self {
        Self { size, ..self }
    }
}

pub use td_pixels::Rect;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Primitive {
    Fill {
        rect: Rect,
        color: u32,
    },
    Glyph {
        x: i64,
        y: i64,
        scalar: char,
        style: GlyphStyle,
    },
    /// A scalar in the hint face (`hint`): `hint::WIDTH` by
    /// `hint::HEIGHT` at the scale, ink only, over whatever the caller
    /// painted.
    Mark {
        x: i64,
        y: i64,
        scalar: char,
        ink: u32,
    },
    /// The picture and magnification supplied by [`Composition::picture_scaled`]
    /// for `id`, blended at the top left of `rect` and clipped to it.
    Image {
        id: u64,
        rect: Rect,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Draw {
    pub clip: Rect,
    pub primitive: Primitive,
}

/// What a raster paints: a composition that knows the surface it was laid
/// out for and streams the draws inside a damage rectangle, in order, with
/// no retained operation list.
pub trait Composition {
    fn surface(&self) -> Surface;
    fn emit(&self, damage: Rect, sink: &mut dyn FnMut(Draw));
    /// The unscaled fallback for a composition that supplies fitted pictures
    /// at their own size. A scene with no pictures keeps the default.
    fn picture(&self, id: u64, with: &mut dyn FnMut(&Fitted)) {
        let _ = (id, with);
    }

    /// Lends the picture and the integer magnification at which to paint it.
    /// An ordinary fitted picture draws at its own size.
    fn picture_scaled(&self, id: u64, with: &mut dyn FnMut(&Fitted, usize)) {
        self.picture(id, &mut |fitted| with(fitted, 1));
    }
}

/// Streams `rect` filled with `color`, clipped to `damage`; nothing when
/// the two do not meet. The fill carries the whole rect and the clip
/// carries where it meets the damage.
pub fn fill(rect: Rect, color: u32, damage: Rect, sink: &mut dyn FnMut(Draw)) {
    if let Some(clip) = rect.intersection(damage) {
        sink(Draw {
            clip,
            primitive: Primitive::Fill { rect, color },
        });
    }
}

/// How far left of its pen a glyph of `size` may hang its ink at `scale`,
/// and so how far past a clip `draw` streams it: one em, in pixels.
pub fn overhang(size: Size, scale: Scale) -> u32 {
    u32::from(size.pixels(scale))
}
