//! Glyph outlines (DESIGN.md, "Glyphs"): an embedded TrueType program's,
//! or a pinned face's standing in for a font the document does not
//! embed, read through td-font into storage charged to the tile's budget
//! and turned into a path of lines and quadratics in user space.

use td_alloc::{Budget, BudgetError, BudgetVec};
use td_coverage::coverage::Segment;
use td_font::cff::Sink;
use td_font::sfnt::{Font, Grow, Outline, Point};
use td_pdf::{Face, Matrix};

/// A `BudgetVec` an outline grows into: a refused charge is td-font's
/// `Error::Refused`.
pub(crate) struct Store<T>(BudgetVec<T>);

impl<T: Copy> Grow<T> for Store<T> {
    fn as_slice(&self) -> &[T] {
        self.0.as_slice()
    }

    fn as_mut_slice(&mut self) -> &mut [T] {
        &mut self.0
    }

    fn clear(&mut self) {
        self.0.clear();
    }

    fn put(&mut self, value: T) -> bool {
        self.0.try_push(value).is_ok()
    }

    fn put_slice(&mut self, values: &[T]) -> bool {
        self.0.try_extend_from_slice(values).is_ok()
    }

    fn truncate(&mut self, len: usize) {
        self.0.truncate(len);
    }
}

pub(crate) type Glyph = Outline<Store<Point>, Store<usize>, Store<u8>>;

/// An outline over storage charged to `budget`.
pub(crate) fn outline(budget: &Budget) -> Result<Glyph, BudgetError> {
    Ok(Outline::with_storage(
        Store(BudgetVec::new(budget)?),
        Store(BudgetVec::new(budget)?),
        Store(BudgetVec::new(budget)?),
    ))
}

/// The pinned faces that stand in for fonts a document does not embed
/// (td-pdf/DESIGN.md §7), each read from bytes the caller keeps: Noto
/// Sans, Noto Serif and JetBrains Mono's regular styles on td. A face
/// that is not given, or does not read, stands in by Sans; with no Sans
/// its glyphs draw nothing and count as skipped.
pub struct Faces<'f> {
    sans: Option<Font<'f>>,
    serif: Option<Font<'f>>,
    mono: Option<Font<'f>>,
}

impl<'f> Faces<'f> {
    pub fn new(sans: Option<&'f [u8]>, serif: Option<&'f [u8]>, mono: Option<&'f [u8]>) -> Self {
        let read = |bytes: Option<&'f [u8]>| bytes.and_then(|bytes| Font::parse(bytes).ok());
        Self {
            sans: read(sans),
            serif: read(serif),
            mono: read(mono),
        }
    }

    /// No faces: every substitute glyph skipped.
    pub fn none() -> Self {
        Self::new(None, None, None)
    }

    pub(crate) fn get(&self, face: Face) -> Option<&Font<'f>> {
        match face {
            Face::Sans => self.sans.as_ref(),
            Face::Serif => self.serif.as_ref(),
            Face::Mono => self.mono.as_ref(),
        }
        .or(self.sans.as_ref())
    }

    /// A character's advance in ems in the face standing for `face`; half
    /// an em where no face is loaded or the face has no glyph for it.
    pub fn advance(&self, face: Face, scalar: char) -> f64 {
        self.get(face)
            .and_then(|font| {
                let glyph = font.glyph(scalar)?;
                let advance = font.advance(glyph)?;
                Some(f64::from(advance) / f64::from(font.units_per_em()))
            })
            .unwrap_or(0.5)
    }
}

/// Appends `outline`'s contours to `path` in the space `em` maps the em
/// square into, the outline being `units` to the em. A contour's implied
/// on-curve points (midway between two off-curve ones) are made as
/// TrueType has them.
pub(crate) fn path(
    outline: &Glyph,
    units: u16,
    em: &Matrix,
    path: &mut BudgetVec<Segment>,
) -> Result<(), BudgetError> {
    let unit = 1.0 / f64::from(units.max(1));
    let place = |p: Point| {
        let (x, y) = em.apply(f64::from(p.x) * unit, f64::from(p.y) * unit);
        (x as f32, y as f32)
    };
    let mid = |a: (f32, f32), b: (f32, f32)| ((a.0 + b.0) / 2.0, (a.1 + b.1) / 2.0);
    for contour in outline.contours() {
        let (Some(&first), Some(&last)) = (contour.first(), contour.last()) else {
            continue;
        };
        // Start at an on-curve point, or midway between the last point
        // and the first when none is on the curve.
        let begin = contour.iter().position(|p| p.on);
        let start = match begin {
            Some(index) => contour.get(index).copied().map_or(place(first), place),
            None => mid(place(last), place(first)),
        };
        path.try_push(Segment::Move(start))?;
        let skip = begin.map_or(0, |index| index + 1);
        let count = contour.len();
        let mut control: Option<(f32, f32)> = None;
        for step in 0..count {
            let Some(&point) = contour.get((skip + step) % count) else {
                continue;
            };
            let at = place(point);
            if point.on {
                path.try_push(match control.take() {
                    Some(c) => Segment::Quad(c, at),
                    None => Segment::Line(at),
                })?;
            } else {
                if let Some(c) = control {
                    path.try_push(Segment::Quad(c, mid(c, at)))?;
                }
                control = Some(at);
            }
        }
        if let Some(c) = control {
            path.try_push(Segment::Quad(c, start))?;
        }
        path.try_push(Segment::Close)?;
    }
    Ok(())
}

/// A CFF glyph's contours appended to a path as td-font hands them over,
/// each point mapped from glyph space by `map` (the program's
/// `FontMatrix`, then the glyph's em square into user space). A refused
/// push refuses the outline.
pub(crate) struct Cubic<'p> {
    pub(crate) path: &'p mut BudgetVec<Segment>,
    pub(crate) map: Matrix,
}

impl Cubic<'_> {
    fn place(&self, x: f32, y: f32) -> (f32, f32) {
        let (x, y) = self.map.apply(f64::from(x), f64::from(y));
        (x as f32, y as f32)
    }
}

impl Sink for Cubic<'_> {
    fn move_to(&mut self, x: f32, y: f32) -> bool {
        let at = self.place(x, y);
        self.path.try_push(Segment::Move(at)).is_ok()
    }

    fn line_to(&mut self, x: f32, y: f32) -> bool {
        let at = self.place(x, y);
        self.path.try_push(Segment::Line(at)).is_ok()
    }

    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) -> bool {
        let (c1, c2, at) = (self.place(x1, y1), self.place(x2, y2), self.place(x, y));
        self.path.try_push(Segment::Cubic(c1, c2, at)).is_ok()
    }

    fn close(&mut self) -> bool {
        self.path.try_push(Segment::Close).is_ok()
    }
}
