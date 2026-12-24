//! What the interpreter hands its caller (DESIGN.md §6.1): each
//! primitive whole, under its transform, its colour already converted.

use crate::Error;

/// An affine transform `[a b c d e f]`, mapping (x, y) to
/// (a x + c y + e, b x + d y + f) as ISO 32000-2 §8.3.4 writes it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Matrix {
    pub a: f64,
    pub b: f64,
    pub c: f64,
    pub d: f64,
    pub e: f64,
    pub f: f64,
}

impl Matrix {
    pub const IDENTITY: Matrix = Matrix {
        a: 1.0,
        b: 0.0,
        c: 0.0,
        d: 1.0,
        e: 0.0,
        f: 0.0,
    };

    /// `self` then `then`: the transform `cm` makes when `self` is its
    /// operand and `then` the current one.
    pub fn then(&self, then: &Matrix) -> Matrix {
        Matrix {
            a: self.a * then.a + self.b * then.c,
            b: self.a * then.b + self.b * then.d,
            c: self.c * then.a + self.d * then.c,
            d: self.c * then.b + self.d * then.d,
            e: self.e * then.a + self.f * then.c + then.e,
            f: self.e * then.b + self.f * then.d + then.f,
        }
    }

    pub fn apply(&self, x: f64, y: f64) -> (f64, f64) {
        (
            self.a * x + self.c * y + self.e,
            self.b * x + self.d * y + self.f,
        )
    }

    /// Every entry finite.
    pub fn is_finite(&self) -> bool {
        [self.a, self.b, self.c, self.d, self.e, self.f]
            .iter()
            .all(|v| v.is_finite())
    }
}

/// One piece of a path, in the space its transform maps from.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Segment {
    Move(f64, f64),
    Line(f64, f64),
    /// A cubic Bézier: two control points, then the end.
    Curve(f64, f64, f64, f64, f64, f64),
    /// Closes the subpath back to its start.
    Close,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FillRule {
    NonZero,
    EvenOdd,
}

/// A colour in sRGB with straight alpha, each component in 0..=1.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rgba {
    pub r: f32,
    pub g: f32,
    pub b: f32,
    pub a: f32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineCap {
    Butt,
    Round,
    Square,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineJoin {
    Miter,
    Round,
    Bevel,
}

/// How a path is stroked, in the space its transform maps from. A
/// width of zero is the thinnest line the device can draw, one pixel
/// wide (ISO 32000-2 §8.4.3.2); the miter limit bounds a miter join's
/// length over the line's width.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Line<'a> {
    pub width: f64,
    pub cap: LineCap,
    pub join: LineJoin,
    pub miter_limit: f64,
    /// Dash lengths, on and off in turn; empty for a solid line.
    pub dash: &'a [f64],
    pub dash_phase: f64,
}

/// What a page met and did not draw (DESIGN.md §6.1): each a gap in the
/// page, not a refusal of it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Missing(u32);

impl Missing {
    pub const NONE: Missing = Missing(0);
    /// An operator skipped: unknown outside `BX`/`EX`, or its operands
    /// of the wrong kind or count.
    pub const OPERATOR: Missing = Missing(1);
    /// A colour space or colour this reader does not convert.
    pub const COLOUR: Missing = Missing(1 << 1);
    /// An image, inline or an XObject.
    pub const IMAGE: Missing = Missing(1 << 2);
    /// Text: a string shown in a font this reader does not show or
    /// draws only approximately, or in a mode whose clip it does not keep.
    pub const TEXT: Missing = Missing(1 << 3);
    /// A shading or pattern.
    pub const SHADING: Missing = Missing(1 << 4);
    /// A soft mask or blend mode drawn without it, or a knockout group
    /// drawn as a plain one.
    pub const TRANSPARENCY: Missing = Missing(1 << 5);
    /// A resource that is absent or not what it should be, or a form
    /// past `MAX_FORM_DEPTH`.
    pub const RESOURCE: Missing = Missing(1 << 6);
    /// A `q` past `MAX_GSTATE`, a font past `MAX_FONTS`, a group past
    /// `MAX_GROUPS`, a tiling fill past `MAX_TILES`, or operands past
    /// `MAX_OPERANDS` or nested past `MAX_NESTING`.
    pub const BOUND: Missing = Missing(1 << 7);
    /// An annotation shown on screen with no appearance this reader
    /// draws (§6.5).
    pub const ANNOTATION: Missing = Missing(1 << 8);

    pub fn contains(self, other: Missing) -> bool {
        self.0 & other.0 == other.0
    }

    pub fn is_none(self) -> bool {
        self.0 == 0
    }

    pub(crate) fn add(&mut self, other: Missing) {
        self.0 |= other.0;
    }
}

/// The caller's painter. Each call is one primitive, whole; an error it
/// returns stops the page with that error. A fill or a clip closes each
/// open subpath, as ISO 32000-2 §8.5.3.3 has it; a stroke leaves an
/// open one open. A shading pattern paints through `shade`, leaving
/// `fill` and `stroke` a colour's (DESIGN.md §6.6).
pub trait Device {
    fn fill(
        &mut self,
        path: &[Segment],
        rule: FillRule,
        transform: &Matrix,
        colour: Rgba,
    ) -> Result<(), Error>;

    fn stroke(
        &mut self,
        path: &[Segment],
        line: &Line<'_>,
        transform: &Matrix,
        colour: Rgba,
    ) -> Result<(), Error>;

    /// Intersects the clip with the path's inside; each push is undone by
    /// one `pop_clip`, innermost first.
    fn push_clip(
        &mut self,
        path: &[Segment],
        rule: FillRule,
        transform: &Matrix,
    ) -> Result<(), Error>;

    fn pop_clip(&mut self) -> Result<(), Error>;

    /// Paints an image, its pixels sampled under `transform` as the
    /// device chooses, masked by its alpha.
    fn image(&mut self, image: &Image<'_>, transform: &Matrix) -> Result<(), Error>;

    /// Draws a glyph: or, with neither fill nor stroke (invisible text),
    /// only takes its text.
    fn glyph(&mut self, glyph: &Glyph<'_>) -> Result<(), Error>;

    /// Pushes, as one clip, the outlines of the glyphs handed with `clip`
    /// since the last push, and forgets them; popped by `pop_clip` like
    /// any other.
    fn push_text_clip(&mut self) -> Result<(), Error>;

    /// Begins a transparency group (DESIGN.md §6.1): what is drawn until
    /// its `end_group` is composited as one layer at `alpha`. `bbox`, in
    /// the space `transform` maps from, bounds what it draws, where the
    /// form gives one.
    fn begin_group(
        &mut self,
        bbox: Option<[f64; 4]>,
        transform: &Matrix,
        alpha: f32,
    ) -> Result<(), Error>;

    /// Paints `shading` over `area` (DESIGN.md §6.6).
    fn shade(&mut self, area: Area<'_>, shading: &Shading<'_>) -> Result<(), Error>;

    /// Ends the group last begun, compositing it.
    fn end_group(&mut self) -> Result<(), Error>;

    /// A substitute face's advance for a character, in ems, for a font
    /// that gives no widths of its own.
    fn advance(&mut self, face: Face, scalar: char) -> f64;
}

/// An image's pixels: eight-bit RGBA with straight alpha, `width` by
/// `height`, rows from the top, no padding. Its transform maps the unit
/// square onto the page, the image's top row along y = 1 and its first
/// column along x = 0, as ISO 32000-2 §8.9.4's image space has it.
#[derive(Clone, Copy, Debug)]
pub struct Image<'a> {
    pub width: usize,
    pub height: usize,
    pub rgba: &'a [u8],
}

/// A face the viewer pins, standing in for a font a document does not
/// embed or embeds in a form this reader does not read (DESIGN.md §6.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Face {
    Sans,
    Serif,
    Mono,
}

/// Where a glyph's outline is.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum GlyphSource<'a> {
    /// An embedded TrueType program (`FontFile2`) and the glyph's id in it;
    /// its outline is in the program's units, `units_per_em` to the em.
    /// The bytes stay where they are until `draw_page` returns, and any
    /// other program of the page at their place is the same bytes
    /// (DESIGN.md §6.4).
    TrueType { program: &'a [u8], glyph: u16 },
    /// An embedded CFF program, bare (`FontFile3` `/Type1C` or
    /// `/CIDFontType0C`) or the `CFF ` table of an OpenType one, and the
    /// glyph's index in it; its outline is in glyph space, which the
    /// program's `FontMatrix` (td-font's `Cff::glyph_matrix`) maps to the
    /// em. Its bytes stay where they are as a TrueType program's do.
    Cff { program: &'a [u8], glyph: u16 },
    /// A substitute face and the character to find in it; none where the
    /// code has no Unicode, which draws nothing.
    Face { face: Face, scalar: Option<char> },
    /// A Type 3 glyph, whose procedure the interpreter plays into the
    /// device's other calls just after: handed over for its text, not
    /// drawn.
    Played,
}

/// One glyph shown, whole.
#[derive(Clone, Copy, Debug)]
pub struct Glyph<'a> {
    pub source: GlyphSource<'a>,
    /// The text the glyph stands for, for find and copy; empty where the
    /// font does not say.
    pub text: &'a str,
    /// Advance in ems before extra character and word spacing, along x or y.
    pub advance: (f64, f64),
    /// Shares the first glyph’s replacement text in an ActualText span.
    pub continuation: bool,
    /// Maps the glyph's em square (one unit an em) into user space: the
    /// font size, horizontal scaling and rise, then the text matrix.
    pub em: Matrix,
    /// The current transform, user space onto the page; a stroke's line
    /// is in user space, as a path's is.
    pub ctm: Matrix,
    /// The colour it is filled with, if its render mode fills.
    pub fill: Option<Rgba>,
    /// The colour and line it is stroked with, if its render mode
    /// strokes.
    pub stroke: Option<(Rgba, Line<'a>)>,
    /// Whether its outline joins the text object's clip (render modes 4
    /// to 7), which `push_text_clip` pushes at its end.
    pub clip: bool,
}

/// A shading's geometry, in shading space (ISO 32000-2 §8.7.4.5.3,
/// §8.7.4.5.4).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ShadingKind {
    /// Colour varies along the axis from (x0, y0) to (x1, y1).
    Axial { x0: f64, y0: f64, x1: f64, y1: f64 },
    /// Colour varies across the circles from (x0, y0, r0) to (x1, y1, r1).
    Radial {
        x0: f64,
        y0: f64,
        r0: f64,
        x1: f64,
        y1: f64,
        r1: f64,
    },
}

/// A shading to paint (DESIGN.md §6.6): its geometry, whether it extends
/// past each end, its colours sampled evenly along it, the first at the
/// start and the last at the end, and the transform from shading space
/// onto the page.
#[derive(Clone, Copy, Debug)]
pub struct Shading<'a> {
    pub kind: ShadingKind,
    pub extend: [bool; 2],
    pub stops: &'a [Rgba],
    pub transform: Matrix,
}

/// Where a shading is painted.
#[derive(Clone, Copy, Debug)]
pub enum Area<'a> {
    /// Everywhere the clip allows (`sh`).
    Clip,
    /// A path filled with a shading pattern.
    Fill(&'a [Segment], FillRule, &'a Matrix),
    /// A path stroked with one.
    Stroke(&'a [Segment], &'a Line<'a>, &'a Matrix),
}
