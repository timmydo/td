//! An SVG drawing painted to a picture at device size (td-page/DESIGN.md §5).
//! td-coverage fills and strokes td-svg's display list. Paints, clips
//! and layers are composited in eight-bit
//! premultiplied BGRA, every byte charged to the caller's term and every
//! step to its work before it is taken.

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

use core::num::NonZeroU16;
use core::sync::atomic::{AtomicBool, Ordering};

use td_alloc::{Budget, BudgetVec, Resident};
use td_coverage::coverage::{
    Affine, ClipRect, FillError, Rasterizer, Region, Rule, Segment, Spans, Work, DEFAULT_FILL_WORK,
    MAX_POINT,
};
use td_coverage::stroke::{Cap, Join, Stroke};
use td_math::f64 as math;
use td_pixels::{Fitted, MAX_PICTURE_AXIS, MAX_PICTURE_PIXELS};
use td_svg::{
    ClipUse, Drawing, Gradient, GradientKind, Op, Paint, Rect, Shape, Span, Spread, Stop,
    Transform, Units,
};

/// How near to nothing a radial gradient's leading term is taken as
/// nothing, relative to its parts: f32's precision, so a focal circle
/// written on its end circle is read there.
const ON_CIRCLE: f64 = 1e-6;

/// Edges one fill or stroke of a picture keeps at most: 2 MiB of them.
/// The costliest of the corpus's drawings made 5118.
pub const MAX_EDGES: usize = 1 << 16;

/// Work a device pixel costs as it is cleared, and a layer's pixel as it
/// is cleared and composited.
pub const PIXEL_WORK: u64 = 1;
const LAYER_WORK: u64 = 2;
/// Work an op costs whatever it draws, and a clip shape whatever it
/// covers: the set-up td-coverage does not charge (about 200 ns).
const OP_WORK: u64 = 32;
const CLIP_SHAPE_WORK: u64 = 32;
/// Work a cell td-coverage reports costs as it is composited, whether or not
/// it changes a pixel: a color's, and a gradient's, whose color is found
/// for it (50 to 75 ns against 5). An op is charged its region's cells
/// before it is drawn and given back those td-coverage did not report.
const CELL_WORK: u64 = 1;
const GRADIENT_CELL_WORK: u64 = 24;
/// Work a mask's pixel costs each time it is cleared or a use is
/// multiplied into it, and each time a clip shape's region holds it.
const MASK_WORK: u64 = 1;
/// Work each row of a fill's or a stroke's region costs whether or not
/// td-coverage reports a cell of it: its sweep visits every row (about 1 and
/// 5 ns).
const FILL_ROW_WORK: u64 = 1;
const STROKE_ROW_WORK: u64 = 5;
/// Shapes a clip use may hold and still be read as one rectangle.
const MAX_RECT_SHAPES: usize = 8;
/// Rows of a mask, a layer or an op between reads of `cancel`.
const CANCEL_ROWS: usize = 64;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    /// The caller's work was spent, or one op's `DEFAULT_FILL_WORK`.
    Work,
    /// A fill or stroke made more than `MAX_EDGES` edges.
    Edges,
    /// The term had not the room.
    Memory,
    /// A size of no pixels, or past `MAX_PICTURE_AXIS` or
    /// `MAX_PICTURE_PIXELS`; or a shape's points past td-coverage's bounds
    /// under its map (a clip shape's clip everything instead).
    Size,
    Cancelled,
    /// Layers that do not balance, or nest past `td_svg::MAX_LAYERS`.
    Layers,
}

impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Self::Work => "drawing work spent",
            Self::Edges => "drawing edges past their bound",
            Self::Memory => "drawing memory refused",
            Self::Size => "drawing size out of range",
            Self::Cancelled => "drawing cancelled",
            Self::Layers => "drawing layers unbalanced",
        })
    }
}

impl core::error::Error for Error {}

impl From<FillError> for Error {
    fn from(error: FillError) -> Self {
        match error {
            FillError::Work => Self::Work,
            FillError::Edges => Self::Edges,
            FillError::Size => Self::Size,
            FillError::Alloc => Self::Memory,
        }
    }
}

impl From<td_alloc::BudgetError> for Error {
    fn from(_: td_alloc::BudgetError) -> Self {
        Self::Memory
    }
}

/// The topmost pointer target at each device pixel, in the SVG element
/// order of the drawing. Zero in the buffer is an uncovered pixel.
pub struct HitMap {
    width: usize,
    count: usize,
    cells: BudgetVec<u16>,
}

impl HitMap {
    fn new(
        drawing: &Drawing,
        width: usize,
        pixels: usize,
        budget: &Budget,
        work: &mut u64,
    ) -> Option<Self> {
        if drawing.target_count() == 0 || drawing.ops().is_empty() {
            return None;
        }
        let left = work.checked_sub(pixels as u64)?;
        let cells = BudgetVec::filled(budget, pixels, 0).ok()?;
        *work = left;
        Some(Self {
            width,
            count: drawing.target_count(),
            cells,
        })
    }

    /// How many SVG elements the source had, including its root.
    pub fn target_count(&self) -> usize {
        self.count
    }

    /// The one-based SVG element number at a device pixel.
    pub fn at(&self, x: usize, y: usize) -> Option<NonZeroU16> {
        if x >= self.width {
            return None;
        }
        let index = y.checked_mul(self.width)?.checked_add(x)?;
        NonZeroU16::new(*self.cells.get(index)?)
    }

    // The rasterizer reports device coordinates even for a layer.
    fn span(&mut self, y: i32, x: i32, len: usize) -> Option<&mut [u16]> {
        let x = usize::try_from(x).ok()?;
        let y = usize::try_from(y).ok()?;
        if x.checked_add(len)? > self.width {
            return None;
        }
        let start = y.checked_mul(self.width)?.checked_add(x)?;
        self.cells.get_mut(start..start.checked_add(len)?)
    }
}

/// `drawing` painted into `width` by `height` device pixels, its viewBox
/// fitted by `Drawing::fit`, charged to `term` and held under it: every
/// buffer charged before it is had, and `work` spent as each op is drawn.
/// Refused whole, its charges returned, for work, edges, memory or
/// `cancel`: never a part of a picture.
pub fn paint(
    drawing: &Drawing,
    width: usize,
    height: usize,
    term: &Budget,
    work: &mut u64,
    cancel: &AtomicBool,
) -> Result<Resident<Fitted>, Error> {
    // Within `MAX_PICTURE_AXIS` once admitted, so exact in f32.
    let onto = (width as f32, height as f32);
    paint_onto(drawing, (width, height), onto, term, work, cancel)
}

/// `paint`, its viewBox fitted to a box `onto`, which may be fractional,
/// and that box stretched onto the `width` by `height` pixels, each axis
/// by its own factor: a box of a fractional size painted whole, its edges
/// on the picture's. `onto` is in device pixels for a picture, and in
/// CSS px for an inline drawing, whose root with no viewBox is not
/// fitted (td-picture's `Paint::inline`).
pub fn paint_onto(
    drawing: &Drawing,
    (width, height): (usize, usize),
    onto: (f32, f32),
    term: &Budget,
    work: &mut u64,
    cancel: &AtomicBool,
) -> Result<Resident<Fitted>, Error> {
    paint_onto_with_hits(drawing, (width, height), onto, term, work, cancel, None)
        .map(|(picture, _)| picture)
}

/// Also record the topmost target of each painted cell under `maps`.
/// A drawing past the map's size or memory limit is painted without it.
pub fn paint_onto_with_hits(
    drawing: &Drawing,
    (width, height): (usize, usize),
    onto: (f32, f32),
    term: &Budget,
    work: &mut u64,
    cancel: &AtomicBool,
    maps: Option<&Budget>,
) -> Result<(Resident<Fitted>, Option<HitMap>), Error> {
    let mut hits = None;
    let pixels = width.checked_mul(height).ok_or(Error::Size)?;
    if width == 0
        || height == 0
        || width > MAX_PICTURE_AXIS
        || height > MAX_PICTURE_AXIS
        || pixels > MAX_PICTURE_PIXELS
    {
        return Err(Error::Size);
    }
    let charge = term.charge(pixels * 4)?;
    spend(work, pixels as u64 * PIXEL_WORK)?;
    let mut picture = Fitted::transparent(term, width, height).ok_or(Error::Memory)?;
    let device = Region {
        left: 0,
        top: 0,
        // Within `MAX_PICTURE_AXIS`.
        right: width as i32,
        bottom: height as i32,
    };
    if let Some(fit) = drawing.fit(onto.0, onto.1) {
        let stretch = Affine {
            a: width as f64 / f64::from(onto.0),
            b: 0.0,
            c: 0.0,
            d: height as f64 / f64::from(onto.1),
            e: 0.0,
            f: 0.0,
        };
        let map = then(stretch, affine(fit));
        let mut painter = Painter::new(drawing, term, work, cancel, map, width)?;
        painter.hits =
            maps.and_then(|memory| HitMap::new(drawing, width, pixels, memory, painter.work));
        painter.ops(&mut picture.bgra, device)?;
        hits = painter.hits;
    }
    let retained = picture.bgra.capacity();
    Ok((Resident::new(picture, charge, retained)?, hits))
}

fn spend(work: &mut u64, units: u64) -> Result<(), Error> {
    *work = work.checked_sub(units).ok_or(Error::Work)?;
    Ok(())
}

/// A td-svg transform in f64.
fn affine(t: Transform) -> Affine {
    Affine {
        a: f64::from(t.a),
        b: f64::from(t.b),
        c: f64::from(t.c),
        d: f64::from(t.d),
        e: f64::from(t.e),
        f: f64::from(t.f),
    }
}

/// `inner` applied first, then `outer`.
fn then(outer: Affine, inner: Affine) -> Affine {
    Affine {
        a: outer.a * inner.a + outer.c * inner.b,
        b: outer.b * inner.a + outer.d * inner.b,
        c: outer.a * inner.c + outer.c * inner.d,
        d: outer.b * inner.c + outer.d * inner.d,
        e: outer.a * inner.e + outer.c * inner.f + outer.e,
        f: outer.b * inner.e + outer.d * inner.f + outer.f,
    }
}

/// The map of the unit square onto `bounds`.
fn unit_onto(bounds: Rect) -> Affine {
    Affine {
        a: f64::from(bounds.width),
        b: 0.0,
        c: 0.0,
        d: f64::from(bounds.height),
        e: f64::from(bounds.x),
        f: f64::from(bounds.y),
    }
}

fn invert(m: Affine) -> Option<Affine> {
    let det = m.a * m.d - m.b * m.c;
    if det == 0.0 || !det.is_finite() {
        return None;
    }
    let inverse = Affine {
        a: m.d / det,
        b: -m.b / det,
        c: -m.c / det,
        d: m.a / det,
        e: (m.c * m.f - m.d * m.e) / det,
        f: (m.b * m.e - m.a * m.f) / det,
    };
    [
        inverse.a, inverse.b, inverse.c, inverse.d, inverse.e, inverse.f,
    ]
    .iter()
    .all(|v| v.is_finite())
    .then_some(inverse)
}

fn apply(m: &Affine, (x, y): (f64, f64)) -> (f64, f64) {
    (m.a * x + m.c * y + m.e, m.b * x + m.d * y + m.f)
}

/// Device bounds being gathered: none yet, or the edges so far.
#[derive(Clone, Copy)]
struct Extent {
    left: f64,
    top: f64,
    right: f64,
    bottom: f64,
}

impl Extent {
    const NONE: Self = Self {
        left: f64::INFINITY,
        top: f64::INFINITY,
        right: f64::NEG_INFINITY,
        bottom: f64::NEG_INFINITY,
    };

    fn add(&mut self, (x, y): (f64, f64)) {
        self.left = self.left.min(x);
        self.top = self.top.min(y);
        self.right = self.right.max(x);
        self.bottom = self.bottom.max(y);
    }

    /// `rect`'s corners under `map`, grown by `grow` of its units each
    /// way first.
    fn of(rect: Rect, map: &Affine, grow: f64) -> Self {
        let (x, y) = (f64::from(rect.x) - grow, f64::from(rect.y) - grow);
        let (r, b) = (
            f64::from(rect.x) + f64::from(rect.width) + grow,
            f64::from(rect.y) + f64::from(rect.height) + grow,
        );
        let mut out = Self::NONE;
        for corner in [(x, y), (r, y), (x, b), (r, b)] {
            out.add(apply(map, corner));
        }
        out
    }

    /// The pixels it touches, a pixel more each way, within `within`.
    fn region(self, within: Region) -> Region {
        let clamp = |v: f64, lo: i32, hi: i32| {
            if v.is_nan() {
                lo
            } else {
                // Clamped first, so the conversion is exact.
                v.clamp(f64::from(lo), f64::from(hi)) as i32
            }
        };
        let left = clamp(math::floor(self.left) - 1.0, within.left, within.right);
        let right = clamp(math::ceil(self.right) + 1.0, within.left, within.right);
        let top = clamp(math::floor(self.top) - 1.0, within.top, within.bottom);
        let bottom = clamp(math::ceil(self.bottom) + 1.0, within.top, within.bottom);
        Region {
            left,
            top,
            right: right.max(left),
            bottom: bottom.max(top),
        }
    }
}

fn empty(r: Region) -> bool {
    r.right <= r.left || r.bottom <= r.top
}

fn intersect(a: Region, b: Region) -> Region {
    let left = a.left.max(b.left);
    let top = a.top.max(b.top);
    Region {
        left,
        top,
        right: a.right.min(b.right).max(left),
        bottom: a.bottom.min(b.bottom).max(top),
    }
}

/// Its rows.
fn rows(r: Region) -> u64 {
    if empty(r) {
        return 0;
    }
    (r.bottom - r.top) as u64
}

/// Its pixels; within the device, so the product fits.
fn area(r: Region) -> usize {
    if empty(r) {
        return 0;
    }
    (r.right - r.left) as usize * (r.bottom - r.top) as usize
}

/// `x` × `y` / 255, rounded, for `x`, `y` at most 255 (or their product
/// at most 65535).
fn div255(v: u32) -> u32 {
    let v = v + 128;
    (v + (v >> 8)) >> 8
}

/// An opacity from 0 to 1 as 0 to 255.
fn level(opacity: f32) -> u32 {
    math::round(f64::from(opacity.clamp(0.0, 1.0) * 255.0)) as u32
}

/// `src` (premultiplied BGRA) over the four bytes of `dst`.
fn over(dst: &mut [u8], src: [u32; 4]) {
    let keep = 255 - src[3].min(255);
    for (d, s) in dst.iter_mut().zip(src) {
        *d = (s + div255(u32::from(*d) * keep)).min(255) as u8;
    }
}

fn td_segment(segment: &td_svg::Segment) -> Segment {
    match *segment {
        td_svg::Segment::Move(p) => Segment::Move(p),
        td_svg::Segment::Line(p) => Segment::Line(p),
        td_svg::Segment::Quad(c, p) => Segment::Quad(c, p),
        td_svg::Segment::Cubic(c1, c2, p) => Segment::Cubic(c1, c2, p),
        td_svg::Segment::Close => Segment::Close,
    }
}

fn rule(rule: td_svg::FillRule) -> Rule {
    match rule {
        td_svg::FillRule::NonZero => Rule::NonZero,
        td_svg::FillRule::EvenOdd => Rule::EvenOdd,
    }
}

/// A gradient ready to color a device pixel: the map back to its own
/// space, its geometry there, its spread and stops.
struct Shader<'a> {
    back: Affine,
    kind: GradientKind,
    spread: Spread,
    stops: &'a [Stop],
}

impl Shader<'_> {
    /// The premultiplied BGRA at the centre of device pixel (x, y); none
    /// where a radial gradient's cone does not reach.
    fn at(&self, x: i32, y: i32) -> [u32; 4] {
        let p = apply(&self.back, (f64::from(x) + 0.5, f64::from(y) + 0.5));
        let Some(t) = offset(self.kind, p) else {
            return [0; 4];
        };
        let t = match self.spread {
            Spread::Pad => t.clamp(0.0, 1.0),
            Spread::Repeat => t - math::floor(t),
            Spread::Reflect => {
                let remainder = t % 2.0;
                let m = if remainder < 0.0 {
                    remainder + 2.0
                } else {
                    remainder
                };
                if m > 1.0 {
                    2.0 - m
                } else {
                    m
                }
            }
        };
        premultiplied(color_at(self.stops, t))
    }
}

/// Where `p` lies along the gradient: a linear one's projection onto its
/// vector, a radial one's largest t whose circle (from the focal circle
/// at 0 to the end circle at 1, its radius not negative) passes through
/// it, none if none does.
fn offset(kind: GradientKind, (px, py): (f64, f64)) -> Option<f64> {
    match kind {
        GradientKind::Linear { x1, y1, x2, y2 } => {
            let (x1, y1) = (f64::from(x1), f64::from(y1));
            let (dx, dy) = (f64::from(x2) - x1, f64::from(y2) - y1);
            let length = dx * dx + dy * dy;
            (length > 0.0).then(|| ((px - x1) * dx + (py - y1) * dy) / length)
        }
        GradientKind::Radial {
            cx,
            cy,
            r,
            fx,
            fy,
            fr,
        } => {
            let (fx, fy, fr) = (f64::from(fx), f64::from(fy), f64::from(fr));
            let (cdx, cdy) = (f64::from(cx) - fx, f64::from(cy) - fy);
            let dr = f64::from(r) - fr;
            let (pdx, pdy) = (px - fx, py - fy);
            let a = cdx * cdx + cdy * cdy - dr * dr;
            let b = pdx * cdx + pdy * cdy + fr * dr;
            let c = pdx * pdx + pdy * pdy - fr * fr;
            let reaches = |t: f64| fr + t * dr >= 0.0;
            // The focal circle on the end circle's edge, within f32's
            // reading of the six numbers: one root.
            if a.abs() <= ON_CIRCLE * (cdx * cdx + cdy * cdy + dr * dr) {
                if b == 0.0 {
                    return None;
                }
                let t = c / (2.0 * b);
                return reaches(t).then_some(t);
            }
            let disc = b * b - a * c;
            if disc < 0.0 {
                return None;
            }
            let root = math::sqrt(disc);
            let (one, two) = ((b + root) / a, (b - root) / a);
            let (high, low) = if one >= two { (one, two) } else { (two, one) };
            if reaches(high) {
                Some(high)
            } else if reaches(low) {
                Some(low)
            } else {
                None
            }
        }
    }
}

/// The straight color at `t`, 0 to 1, between the stops about it,
/// interpolated channel by channel in sRGB, not premultiplied (SVG's
/// rule): the first stop's before it, the last's after, and at stops of
/// one offset the later.
fn color_at(stops: &[Stop], t: f64) -> [f64; 4] {
    let channels = |s: &Stop| {
        [
            f64::from(s.color.blue),
            f64::from(s.color.green),
            f64::from(s.color.red),
            f64::from(s.color.alpha),
        ]
    };
    let next = stops.partition_point(|s| f64::from(s.offset) <= t);
    match (
        next.checked_sub(1).and_then(|i| stops.get(i)),
        stops.get(next),
    ) {
        (Some(before), Some(after)) => {
            let (from, to) = (f64::from(before.offset), f64::from(after.offset));
            let f = if to > from {
                (t - from) / (to - from)
            } else {
                1.0
            };
            let (a, b) = (channels(before), channels(after));
            [0, 1, 2, 3].map(|i| {
                let (a, b) = (a.get(i).copied(), b.get(i).copied());
                let (a, b) = (a.unwrap_or(0.0), b.unwrap_or(0.0));
                a + (b - a) * f
            })
        }
        (Some(last), None) => channels(last),
        (None, Some(first)) => channels(first),
        (None, None) => [0.0; 4],
    }
}

/// A straight BGRA color, each channel rounded, premultiplied by its
/// alpha.
fn premultiplied([b, g, r, a]: [f64; 4]) -> [u32; 4] {
    let round = |v: f64| math::round(v).clamp(0.0, 255.0) as u32;
    let alpha = round(a);
    [
        div255(round(b) * alpha),
        div255(round(g) * alpha),
        div255(round(r) * alpha),
        alpha,
    ]
}

enum Source<'a> {
    Solid([u32; 4]),
    Gradient(Shader<'a>),
}

/// Where a fill's or a stroke's coverage goes: each covered cell of the
/// target, times the clip's mask there and the opacity, of the paint,
/// over what the target holds; the cells counted for their work.
struct Sink<'a> {
    hits: Option<(&'a mut HitMap, NonZeroU16)>,
    pixels: &'a mut [u8],
    rect: Region,
    mask: Option<(&'a [u8], Region)>,
    source: &'a Source<'a>,
    opacity: u32,
    /// Cells td-coverage reported, each paid for whatever it changed.
    visited: u64,
    cancel: &'a AtomicBool,
    /// The row last reported, the rows reported, and whether `cancel` was
    /// found set among them: then nothing more is painted.
    row: i32,
    rows: usize,
    stopped: bool,
}

impl<'a> Sink<'a> {
    fn new(
        pixels: &'a mut [u8],
        rect: Region,
        mask: Option<(&'a [u8], Region)>,
        source: &'a Source<'a>,
        opacity: u32,
        cancel: &'a AtomicBool,
    ) -> Self {
        Self {
            pixels,
            rect,
            mask,
            source,
            opacity,
            hits: None,
            visited: 0,
            cancel,
            row: i32::MIN,
            rows: 0,
            stopped: false,
        }
    }

    /// Whether row `y` is painted: not once `cancel` is found set.
    fn painting(&mut self, y: i32) -> bool {
        if !self.stopped && y != self.row {
            self.row = y;
            self.stopped = walk(self.cancel, self.rows).is_err();
            self.rows += 1;
        }
        !self.stopped
    }

    fn cell(&mut self, y: i32, x: i32, cover: u8) {
        let cover = u32::from(cover);
        if cover == 0 {
            return;
        }
        let mask = match self.mask {
            None => 255,
            Some((mask, rect)) => {
                if x < rect.left || x >= rect.right || y < rect.top || y >= rect.bottom {
                    return;
                }
                let at = (y - rect.top) as usize * (rect.right - rect.left) as usize
                    + (x - rect.left) as usize;
                u32::from(mask.get(at).copied().unwrap_or(0))
            }
        };
        // One rounding for the three factors.
        let k = (cover * mask * self.opacity + 32_512) / 65_025;
        if k == 0 {
            return;
        }
        let rect = self.rect;
        if x < rect.left || x >= rect.right || y < rect.top || y >= rect.bottom {
            return;
        }
        let at = ((y - rect.top) as usize * (rect.right - rect.left) as usize
            + (x - rect.left) as usize)
            * 4;
        let color = match self.source {
            Source::Solid(color) => *color,
            Source::Gradient(shader) => shader.at(x, y),
        };
        if let Some(dst) = self.pixels.get_mut(at..at + 4) {
            if let Some((map, target)) = &mut self.hits {
                if let Some(cell) = map.span(y, x, 1) {
                    cell.fill(target.get());
                }
            }
            over(dst, color.map(|c| div255(c * k)));
        }
    }
}

impl Sink<'_> {
    /// Row `y`'s cells from `x`, `len` of them, covered by `cover`, of a
    /// color: the run within the target and the mask, each cell as `cell`
    /// makes it, one factor and one source for an even run without a
    /// mask.
    fn run(&mut self, color: [u32; 4], y: i32, x: i32, len: u32, cover: Cover<'_>) {
        let rect = self.rect;
        let mut from = x.max(rect.left);
        let mut to = x.saturating_add_unsigned(len).min(rect.right);
        let mut mask: &[u8] = &[];
        if let Some((held, m)) = self.mask {
            from = from.max(m.left);
            to = to.min(m.right);
            if y < m.top || y >= m.bottom || from >= to {
                return;
            }
            let row = (y - m.top) as usize * (m.right - m.left) as usize;
            let run = (row + (from - m.left) as usize)..(row + (to - m.left) as usize);
            let Some(run) = held.get(run) else {
                return;
            };
            mask = run;
        }
        if y < rect.top || y >= rect.bottom || from >= to {
            return;
        }
        let row = (y - rect.top) as usize * (rect.right - rect.left) as usize;
        let run = (row + (from - rect.left) as usize) * 4..(row + (to - rect.left) as usize) * 4;
        let Some(run) = self.pixels.get_mut(run) else {
            return;
        };
        let cells = run.as_chunks_mut::<4>().0;
        let opacity = self.opacity;
        let (hits, target) = match &mut self.hits {
            Some((map, target)) => (
                map.span(y, from, cells.len()).unwrap_or_default(),
                target.get(),
            ),
            None => (<&mut [u16]>::default(), 0),
        };
        let mut paint = |i: usize, dst: &mut [u8; 4], cover: u8, mask: u8| {
            let k = (u32::from(cover) * u32::from(mask) * opacity + 32_512) / 65_025;
            if k != 0 {
                if let Some(cell) = hits.get_mut(i) {
                    *cell = target;
                }
                over(dst, color.map(|c| div255(c * k)));
            }
        };
        match (cover, self.mask.is_some()) {
            (Cover::Even(cover), false) => {
                let k = (u32::from(cover) * 255 * opacity + 32_512) / 65_025;
                if k == 0 {
                    return;
                }
                let src = color.map(|c| div255(c * k));
                hits.fill(target);
                for dst in cells {
                    over(dst, src);
                }
            }
            (Cover::Even(cover), true) => {
                for (i, (dst, &m)) in cells.iter_mut().zip(mask).enumerate() {
                    paint(i, dst, cover, m);
                }
            }
            (Cover::Each(each), masked) => {
                let Some(each) = each.get((from - x) as usize..) else {
                    return;
                };
                for (i, (dst, &cover)) in cells.iter_mut().zip(each).enumerate() {
                    let m = if masked {
                        mask.get(i).copied().unwrap_or(0)
                    } else {
                        255
                    };
                    paint(i, dst, cover, m);
                }
            }
        }
    }
}

/// A run's cover: one for all its cells, or each its own.
#[derive(Clone, Copy)]
enum Cover<'c> {
    Even(u8),
    Each(&'c [u8]),
}

impl Spans for Sink<'_> {
    fn span(&mut self, y: i32, x: i32, alpha: &[u8]) {
        self.visited += alpha.len() as u64;
        if !self.painting(y) {
            return;
        }
        let &Source::Solid(color) = self.source else {
            for (i, &cover) in alpha.iter().enumerate() {
                self.cell(y, x.saturating_add(i as i32), cover);
            }
            return;
        };
        let len = u32::try_from(alpha.len()).unwrap_or(u32::MAX);
        self.run(color, y, x, len, Cover::Each(alpha));
    }

    fn solid(&mut self, y: i32, x: i32, len: u32, alpha: u8) {
        self.visited += u64::from(len);
        if !self.painting(y) {
            return;
        }
        let &Source::Solid(color) = self.source else {
            for i in 0..len {
                self.cell(y, x.saturating_add(i as i32), alpha);
            }
            return;
        };
        self.run(color, y, x, len, Cover::Even(alpha));
    }
}

/// Where a clip shape's coverage goes: added into the mask, saturating.
struct Union<'a> {
    cover: &'a mut [u8],
    rect: Region,
}

impl Union<'_> {
    fn cell(&mut self, y: i32, x: i32, alpha: u8) {
        let rect = self.rect;
        if x < rect.left || x >= rect.right || y < rect.top || y >= rect.bottom {
            return;
        }
        let at =
            (y - rect.top) as usize * (rect.right - rect.left) as usize + (x - rect.left) as usize;
        if let Some(c) = self.cover.get_mut(at) {
            *c = c.saturating_add(alpha);
        }
    }
}

impl Spans for Union<'_> {
    fn span(&mut self, y: i32, x: i32, alpha: &[u8]) {
        for (i, &a) in alpha.iter().enumerate() {
            self.cell(y, x.saturating_add(i as i32), a);
        }
    }

    fn solid(&mut self, y: i32, x: i32, len: u32, alpha: u8) {
        for i in 0..len {
            self.cell(y, x.saturating_add(i as i32), alpha);
        }
    }
}

/// A clip span over the target it was made for: the device rectangle its
/// rectangular uses meet in, and the mask the rest make over `rect`, the
/// pixels it can cover; none if every use is a rectangle.
struct Mask {
    span: Span,
    target: Region,
    rect: Region,
    clip: Option<ClipRect>,
    cover: Option<BudgetVec<u8>>,
}

/// An open layer: its pixels over `rect`, and the opacity it is
/// composited at.
struct Layer {
    rect: Region,
    pixels: BudgetVec<u8>,
    opacity: u32,
}

struct Painter<'a> {
    drawing: &'a Drawing,
    term: &'a Budget,
    work: &'a mut u64,
    cancel: &'a AtomicBool,
    fit: Affine,
    rasterizer: Rasterizer,
    mask: Option<Mask>,
    hits: Option<HitMap>,
    /// The rasterizer's scratch, charged for the painting.
    _scratch: td_alloc::Charge,
}

impl<'a> Painter<'a> {
    fn new(
        drawing: &'a Drawing,
        term: &'a Budget,
        work: &'a mut u64,
        cancel: &'a AtomicBool,
        fit: Affine,
        width: usize,
    ) -> Result<Self, Error> {
        let rasterizer = Rasterizer::new().with_edge_limit(MAX_EDGES);
        let scratch = term.charge(rasterizer.scratch_bound(width))?;
        Ok(Self {
            drawing,
            term,
            work,
            cancel,
            fit,
            rasterizer,
            mask: None,
            hits: None,
            _scratch: scratch,
        })
    }

    fn cancelled(&self) -> Result<(), Error> {
        cancelled(self.cancel)
    }

    /// Every op, the device's pixels over `device` the target outside
    /// any layer.
    fn ops(&mut self, device: &mut [u8], whole: Region) -> Result<(), Error> {
        let mut layers: [Option<Layer>; td_svg::MAX_LAYERS] = [None, None];
        let mut open = 0usize;
        let mut hidden_hits = None;
        for op in self.drawing.ops() {
            self.cancelled()?;
            spend(self.work, OP_WORK)?;
            match op {
                Op::Push { opacity, bounds } => {
                    let parent = match open.checked_sub(1).and_then(|i| layers.get(i)) {
                        Some(Some(layer)) => layer.rect,
                        _ => whole,
                    };
                    let rect = Extent::of(*bounds, &self.fit, 0.0).region(parent);
                    let pixels = area(rect);
                    spend(self.work, pixels as u64 * LAYER_WORK)?;
                    let layer = Layer {
                        rect,
                        pixels: BudgetVec::filled(self.term, pixels * 4, 0)?,
                        opacity: level(*opacity),
                    };
                    // Only the outermost layer that rounds to transparent
                    // suspends hits. Keep drawing its ordinary pixels.
                    if layer.opacity == 0 && hidden_hits.is_none() {
                        hidden_hits = self.hits.take().map(|hits| (open, hits));
                    }
                    let slot = layers.get_mut(open).ok_or(Error::Layers)?;
                    *slot = Some(layer);
                    open += 1;
                }
                Op::Pop => {
                    let index = open.checked_sub(1).ok_or(Error::Layers)?;
                    let layer = layers
                        .get_mut(index)
                        .and_then(Option::take)
                        .ok_or(Error::Layers)?;
                    open = index;
                    if hidden_hits
                        .as_ref()
                        .is_some_and(|(depth, _)| *depth == index)
                    {
                        self.hits = hidden_hits.take().map(|(_, hits)| hits);
                    }
                    match index.checked_sub(1).and_then(|i| layers.get_mut(i)) {
                        Some(Some(parent)) => {
                            composite(&mut parent.pixels, parent.rect, &layer, self.cancel)?
                        }
                        _ => composite(device, whole, &layer, self.cancel)?,
                    }
                }
                Op::Shape(shape) => {
                    let target = match open.checked_sub(1).and_then(|i| layers.get_mut(i)) {
                        Some(Some(layer)) => (&mut *layer.pixels, layer.rect),
                        _ => (&mut *device, whole),
                    };
                    self.shape(shape, target.0, target.1)?;
                }
            }
        }
        if open != 0 {
            return Err(Error::Layers);
        }
        Ok(())
    }

    /// `shape` filled and then stroked into `pixels` over `rect`.
    fn shape(&mut self, shape: &Shape, pixels: &mut [u8], rect: Region) -> Result<(), Error> {
        if empty(rect) {
            return Ok(());
        }
        let map = then(self.fit, affine(shape.transform));
        let reach = shape.stroke.map_or(0.0, |stroke| {
            let half = f64::from(stroke.width) / 2.0;
            let miter = match stroke.join {
                td_svg::Join::Miter => f64::from(stroke.miter_limit),
                _ => 1.0,
            };
            half * miter.max(core::f64::consts::SQRT_2)
        });
        let mut region = Extent::of(shape.bounds, &map, reach).region(rect);
        let fill = shape
            .fill
            .filter(|fill| level(fill.opacity * shape.opacity) > 0);
        let stroke = shape
            .stroke
            .filter(|stroke| level(stroke.opacity * shape.opacity) > 0);
        if empty(region) || (fill.is_none() && stroke.is_none()) {
            return Ok(());
        }
        let clipped = shape.clip.len > 0;
        if clipped {
            let mask = self.mask(shape.clip, rect)?;
            region = intersect(region, mask);
        }
        if empty(region) {
            return Ok(());
        }
        let segments = self.drawing.segments(shape.path);
        if let Some(fill) = fill {
            if let Some(source) = self.source(fill.paint, shape, &map) {
                let cell_cost =
                    cell_work(&source) + u64::from(self.hits.is_some() && shape.target.is_some());
                let reserved = area(region) as u64 * cell_cost;
                spend(self.work, reserved)?;
                let (mask, clip) = match (&self.mask, clipped) {
                    (Some(mask), true) => {
                        (mask.cover.as_deref().map(|c| (c, mask.rect)), mask.clip)
                    }
                    _ => (None, None),
                };
                let opacity = level(fill.opacity * shape.opacity);
                let mut sink = Sink::new(&mut *pixels, rect, mask, &source, opacity, self.cancel);
                sink.hits = self.hits.as_mut().zip(shape.target);
                let budget = (*self.work).min(DEFAULT_FILL_WORK);
                let mut work = Work::new(budget);
                let filled = self.rasterizer.fill_within(
                    self.term,
                    segments.iter().map(td_segment),
                    &map,
                    rule(fill.rule),
                    region,
                    clip,
                    &mut work,
                    &mut sink,
                );
                if sink.stopped {
                    return Err(Error::Cancelled);
                }
                let used = sink.visited * cell_cost + rows(region) * FILL_ROW_WORK;
                spend(self.work, budget - work.left())?;
                settle(self.work, reserved, used)?;
                filled?;
            }
        }
        match stroke {
            Some(stroke) => self.stroke(shape, stroke, &map, pixels, rect, region, clipped),
            None => Ok(()),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn stroke(
        &mut self,
        shape: &Shape,
        stroke: td_svg::Stroke,
        map: &Affine,
        pixels: &mut [u8],
        rect: Region,
        region: Region,
        clipped: bool,
    ) -> Result<(), Error> {
        let Some(source) = self.source(stroke.paint, shape, map) else {
            return Ok(());
        };
        let cell_cost =
            cell_work(&source) + u64::from(self.hits.is_some() && shape.target.is_some());
        let reserved = area(region) as u64 * cell_cost;
        spend(self.work, reserved)?;
        let pen = Stroke {
            width: f64::from(stroke.width),
            join: match stroke.join {
                td_svg::Join::Miter => Join::Miter,
                td_svg::Join::Round => Join::Round,
                td_svg::Join::Bevel => Join::Bevel,
            },
            cap: match stroke.cap {
                td_svg::Cap::Butt => Cap::Butt,
                td_svg::Cap::Round => Cap::Round,
                td_svg::Cap::Square => Cap::Square,
            },
            miter_limit: f64::from(stroke.miter_limit),
            dashes: self.drawing.dashes(stroke.dashes),
            dash_offset: f64::from(stroke.dash_offset),
        };
        let (mask, clip) = match (&self.mask, clipped) {
            (Some(mask), true) => (mask.cover.as_deref().map(|c| (c, mask.rect)), mask.clip),
            _ => (None, None),
        };
        let opacity = level(stroke.opacity * shape.opacity);
        let mut sink = Sink::new(pixels, rect, mask, &source, opacity, self.cancel);
        sink.hits = self.hits.as_mut().zip(shape.target);
        let budget = (*self.work).min(DEFAULT_FILL_WORK);
        let mut work = Work::new(budget);
        let segments = self.drawing.segments(shape.path);
        let stroked = self.rasterizer.stroke_within(
            self.term,
            segments.iter().map(td_segment),
            map,
            &pen,
            region,
            clip,
            &mut work,
            &mut sink,
        );
        if sink.stopped {
            return Err(Error::Cancelled);
        }
        let used = sink.visited * cell_cost + rows(region) * STROKE_ROW_WORK;
        spend(self.work, budget - work.left())?;
        settle(self.work, reserved, used)?;
        stroked?;
        Ok(())
    }

    /// The paint a shape's fill or stroke takes: none for a gradient
    /// whose map collapses.
    fn source(&self, paint: Paint, shape: &Shape, map: &Affine) -> Option<Source<'a>> {
        match paint {
            Paint::Color(c) => Some(Source::Solid(premultiplied([
                f64::from(c.blue),
                f64::from(c.green),
                f64::from(c.red),
                f64::from(c.alpha),
            ]))),
            Paint::Gradient(index) => {
                let gradient: &Gradient = self.drawing.gradient(index)?;
                let space = match gradient.units {
                    Units::ObjectBoundingBox => then(*map, unit_onto(shape.bounds)),
                    Units::UserSpaceOnUse => *map,
                };
                let back = invert(then(space, affine(gradient.transform)))?;
                Some(Source::Gradient(Shader {
                    back,
                    kind: gradient.kind,
                    spread: gradient.spread,
                    stops: self.drawing.stops(gradient.stops),
                }))
            }
        }
    }

    /// The device pixels clip span `span` lets a shape cover within
    /// `target`: its rectangle uses met in one exact rectangle, the rest
    /// masked within it; made unless the one kept is that span's over it.
    fn mask(&mut self, span: Span, target: Region) -> Result<Region, Error> {
        if let Some(mask) = &self.mask {
            if mask.span == span && mask.target == target {
                return Ok(mask.rect);
            }
        }
        self.mask = None;
        let uses = self.drawing.clip_uses(span);
        // The uses that are each one rectangle meet in one, the fill's
        // own exact clip; the rest are masked within it.
        let mut boxed = 0u64;
        let mut clip: Option<[f64; 4]> = None;
        for (index, clip_use) in uses.iter().enumerate().take(64) {
            let Some(r) = self.use_rectangle(clip_use)? else {
                continue;
            };
            boxed |= 1 << index;
            clip = Some(match clip {
                None => r,
                Some(c) => [
                    c[0].max(r[0]),
                    c[1].max(r[1]),
                    c[2].min(r[2]),
                    c[3].min(r[3]),
                ],
            });
        }
        let bound = clip.map_or(target, |c| intersect(target, pixels_of(c)));
        let masked = |index: usize| index >= 64 || boxed & (1 << index) == 0;
        let clip = clip.map(|[left, top, right, bottom]| ClipRect {
            left,
            top,
            right,
            bottom,
        });
        if (0..uses.len()).all(|index| !masked(index)) {
            self.mask = Some(Mask {
                span,
                target,
                rect: bound,
                clip,
                cover: None,
            });
            return Ok(bound);
        }
        let uses = || {
            uses.iter()
                .enumerate()
                .filter(move |&(index, _)| masked(index))
                .map(|(_, clip_use)| clip_use)
        };
        let count = uses().count();
        // Where every masked use's clip shapes reach.
        let mut rect = bound;
        for clip_use in uses() {
            let mut extent = Extent::NONE;
            for (map, shape) in self.clip_shapes(clip_use) {
                self.reach(&map, shape, &mut extent)?;
            }
            rect = intersect(rect, extent.region(target));
        }
        let pixels = area(rect);
        let width = (rect.right - rect.left).max(0) as usize;
        // Cleared as they are had: a second use's coverage too.
        let second = if count > 1 { pixels } else { 0 };
        spend(self.work, (pixels + second) as u64 * MASK_WORK)?;
        let mut cover = BudgetVec::filled(self.term, pixels, 0u8)?;
        let mut scratch = BudgetVec::filled(self.term, second, 0u8)?;
        'uses: for (index, clip_use) in uses().enumerate() {
            if empty(rect) {
                break;
            }
            let into: &mut [u8] = if index == 0 { &mut cover } else { &mut scratch };
            if index > 1 {
                spend(self.work, pixels as u64 * MASK_WORK)?;
                into.fill(0);
            }
            for (map, shape) in self.clip_shapes(clip_use) {
                self.cancelled()?;
                spend(self.work, CLIP_SHAPE_WORK)?;
                let mut extent = Extent::NONE;
                self.reach(&map, shape, &mut extent)?;
                let region = intersect(rect, extent.region(rect));
                if empty(region) {
                    continue;
                }
                spend(self.work, area(region) as u64 * MASK_WORK)?;
                let budget = (*self.work).min(DEFAULT_FILL_WORK);
                let mut work = Work::new(budget);
                let mut union = Union {
                    cover: &mut *into,
                    rect,
                };
                let filled = self.rasterizer.fill(
                    self.term,
                    self.drawing.segments(shape.path).iter().map(td_segment),
                    &map,
                    rule(shape.rule),
                    region,
                    &mut work,
                    &mut union,
                );
                spend(self.work, budget - work.left())?;
                match filled {
                    // Past td-coverage's point bounds the use clips everything,
                    // and so the span.
                    Err(FillError::Size) => {
                        rect = Region {
                            right: rect.left,
                            bottom: rect.top,
                            ..rect
                        };
                        break 'uses;
                    }
                    other => other?,
                }
            }
            if index > 0 {
                spend(self.work, pixels as u64 * MASK_WORK)?;
                let rows = cover
                    .chunks_mut(width.max(1))
                    .zip(scratch.chunks(width.max(1)));
                for (row, (c, s)) in rows.enumerate() {
                    walk(self.cancel, row)?;
                    for (c, s) in c.iter_mut().zip(s) {
                        *c = div255(u32::from(*c) * u32::from(*s)) as u8;
                    }
                }
            }
        }
        drop(scratch);
        self.mask = Some(Mask {
            span,
            target,
            rect,
            clip,
            cover: Some(cover),
        });
        Ok(rect)
    }

    /// The device rectangle `clip_use` is, if its clip is one: at most
    /// `MAX_RECT_SHAPES` shapes, each a rectangle under its map, one of
    /// them holding the rest; charged as a clip shape and its segments
    /// each. Past td-coverage's bounds it is nothing, and clips everything.
    fn use_rectangle(&mut self, clip_use: &ClipUse) -> Result<Option<[f64; 4]>, Error> {
        let mut hull: Option<[f64; 4]> = None;
        let (mut shapes, mut segments) = (0u64, 0u64);
        for (map, shape) in self.clip_shapes(clip_use) {
            let path = self.drawing.segments(shape.path);
            if shapes as usize >= MAX_RECT_SHAPES {
                return Ok(None);
            }
            let Some(r) = rectangle(path, &map) else {
                return Ok(None);
            };
            shapes += 1;
            segments += path.len() as u64;
            hull = Some(match hull {
                None => r,
                Some(h) => [
                    h[0].min(r[0]),
                    h[1].min(r[1]),
                    h[2].max(r[2]),
                    h[3].max(r[3]),
                ],
            });
        }
        let Some(hull) = hull else {
            return Ok(None);
        };
        // The union is a rectangle when one shape is the hull.
        let mut holds = false;
        for (map, shape) in self.clip_shapes(clip_use) {
            if rectangle(self.drawing.segments(shape.path), &map) == Some(hull) {
                holds = true;
                break;
            }
        }
        if !holds {
            return Ok(None);
        }
        spend(self.work, shapes * CLIP_SHAPE_WORK + segments)?;
        if !hull.iter().all(|v| v.abs() <= MAX_POINT) {
            return Ok(Some([0.0; 4]));
        }
        Ok(Some(hull))
    }

    /// `shape`'s points, control points too, under `map` added to
    /// `extent`: a unit of work a segment.
    fn reach(
        &mut self,
        map: &Affine,
        shape: &td_svg::ClipShape,
        extent: &mut Extent,
    ) -> Result<(), Error> {
        let segments = self.drawing.segments(shape.path);
        spend(self.work, segments.len() as u64)?;
        for segment in segments {
            let points: &[(f32, f32)] = match segment {
                td_svg::Segment::Move(p) | td_svg::Segment::Line(p) => core::slice::from_ref(p),
                td_svg::Segment::Quad(c, p) => &[*c, *p],
                td_svg::Segment::Cubic(c1, c2, p) => &[*c1, *c2, *p],
                td_svg::Segment::Close => &[],
            };
            for &(x, y) in points {
                extent.add(apply(map, (f64::from(x), f64::from(y))));
            }
        }
        Ok(())
    }

    /// The shapes of `clip_use`'s clip, each with its map to the device.
    fn clip_shapes(
        &self,
        clip_use: &ClipUse,
    ) -> impl Iterator<Item = (Affine, &'a td_svg::ClipShape)> + 'a {
        let drawing = self.drawing;
        let clip = drawing.clip(clip_use.clip);
        let mut base = then(self.fit, affine(clip_use.transform));
        if let Some(clip) = clip {
            base = then(base, affine(clip.transform));
            if clip.units == Units::ObjectBoundingBox {
                base = then(base, unit_onto(clip_use.bounds));
            }
        }
        clip.map(|clip| drawing.clip_shapes(clip.shapes))
            .unwrap_or_default()
            .iter()
            .map(move |shape| (then(base, affine(shape.transform)), shape))
    }
}

/// The device rectangle `path` is under `map`, if it is one: a move and
/// three lines, or four back to the first point, each along the other
/// axis than the last, closed or not, and moves after it that draw
/// nothing (a `z m 0 0` ending), under a map that neither rotates nor
/// skews. Not finite, it is none.
fn rectangle(path: &[td_svg::Segment], map: &Affine) -> Option<[f64; 4]> {
    if map.b != 0.0 || map.c != 0.0 || path.len() > 8 {
        return None;
    }
    let mut path = path;
    while let Some((td_svg::Segment::Move(_), rest)) = path.split_last() {
        path = rest;
    }
    let mut corners = [(0.0f32, 0.0f32); 5];
    let mut count = 0;
    for (index, segment) in path.iter().enumerate() {
        let corner = match (index, segment) {
            (0, td_svg::Segment::Move(p)) => *p,
            (1.., td_svg::Segment::Line(p)) => *p,
            (1.., td_svg::Segment::Close) if index + 1 == path.len() => continue,
            _ => return None,
        };
        *corners.get_mut(count)? = corner;
        count += 1;
    }
    let [p0, p1, p2, p3, p4] = corners;
    if !(count == 4 || (count == 5 && p4 == p0)) {
        return None;
    }
    let across = |p: (f32, f32), q: (f32, f32)| p.1 == q.1;
    let down = |p: (f32, f32), q: (f32, f32)| p.0 == q.0;
    let turns = (across(p0, p1) && down(p1, p2) && across(p2, p3) && down(p3, p0))
        || (down(p0, p1) && across(p1, p2) && down(p2, p3) && across(p3, p0));
    if !turns {
        return None;
    }
    let point = |(x, y): (f32, f32)| apply(map, (f64::from(x), f64::from(y)));
    let (a, c) = (point(p0), point(p2));
    [a.0, a.1, c.0, c.1]
        .iter()
        .all(|v| v.is_finite())
        .then_some([a.0.min(c.0), a.1.min(c.1), a.0.max(c.0), a.1.max(c.1)])
}

/// The pixels a device rectangle reaches, within i32's range.
fn pixels_of([left, top, right, bottom]: [f64; 4]) -> Region {
    let at = |v: f64| v.clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32;
    let (l, t) = (at(math::floor(left)), at(math::floor(top)));
    Region {
        left: l,
        top: t,
        right: at(math::ceil(right)).max(l),
        bottom: at(math::ceil(bottom)).max(t),
    }
}

/// `reserved` given back but for `used`, or `used` past it spent.
fn settle(work: &mut u64, reserved: u64, used: u64) -> Result<(), Error> {
    match used.checked_sub(reserved) {
        Some(more) => spend(work, more),
        None => {
            *work = work.saturating_add(reserved - used);
            Ok(())
        }
    }
}

fn cell_work(source: &Source<'_>) -> u64 {
    match source {
        Source::Solid(_) => CELL_WORK,
        Source::Gradient(_) => GRADIENT_CELL_WORK,
    }
}

fn cancelled(cancel: &AtomicBool) -> Result<(), Error> {
    #[cfg(test)]
    tests::reading(cancel);
    if cancel.load(Ordering::SeqCst) {
        return Err(Error::Cancelled);
    }
    Ok(())
}

/// Row `row` of a long loop: `cancel` is read every `CANCEL_ROWS` rows.
fn walk(cancel: &AtomicBool, row: usize) -> Result<(), Error> {
    #[cfg(test)]
    tests::walking(cancel);
    if row.is_multiple_of(CANCEL_ROWS) {
        return cancelled(cancel);
    }
    Ok(())
}

/// `layer` over `pixels` (covering `rect`) at its opacity.
fn composite(
    pixels: &mut [u8],
    rect: Region,
    layer: &Layer,
    cancel: &AtomicBool,
) -> Result<(), Error> {
    let from = layer.rect;
    let stride = (rect.right - rect.left).max(0) as usize;
    let width = (from.right - from.left).max(0) as usize;
    for (row, y) in (from.top..from.bottom).enumerate() {
        walk(cancel, row)?;
        if y < rect.top || y >= rect.bottom || from.left < rect.left || from.right > rect.right {
            continue;
        }
        let at = ((y - rect.top) as usize * stride + (from.left - rect.left) as usize) * 4;
        let src = layer.pixels.get(row * width * 4..(row + 1) * width * 4);
        let dst = pixels.get_mut(at..at + width * 4);
        if let (Some(src), Some(dst)) = (src, dst) {
            for (d, s) in dst
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(src.as_chunks::<4>().0)
            {
                over(d, s.map(|c| div255(u32::from(c) * layer.opacity)));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use std::cell::Cell;

    thread_local! {
        /// Rows walked before `cancel` is set, and rows walked once it is.
        static ROWS: Cell<Option<usize>> = const { Cell::new(None) };
        static SINCE: Cell<usize> = const { Cell::new(0) };
        /// Reads of `cancel` before the one that finds it set.
        static READS: Cell<Option<usize>> = const { Cell::new(None) };
    }

    fn tick(left: Option<usize>, cancel: &AtomicBool) -> Option<usize> {
        match left {
            Some(0) => {
                cancel.store(true, Ordering::SeqCst);
                None
            }
            other => other.map(|n| n - 1),
        }
    }

    pub(super) fn walking(cancel: &AtomicBool) {
        if cancel.load(Ordering::SeqCst) {
            SINCE.set(SINCE.get() + 1);
        }
        ROWS.set(tick(ROWS.get(), cancel));
    }

    pub(super) fn reading(cancel: &AtomicBool) {
        READS.set(tick(READS.get(), cancel));
    }

    /// `run`'s result with `cancel` set as row `rows` is walked or after
    /// `reads` reads of it, and the rows walked once it was set.
    fn tripped<T>(
        rows: Option<usize>,
        reads: Option<usize>,
        run: impl FnOnce() -> Result<T, Error>,
    ) -> (Result<T, Error>, usize) {
        ROWS.set(rows);
        READS.set(reads);
        SINCE.set(0);
        let got = run();
        ROWS.set(None);
        READS.set(None);
        (got, SINCE.get())
    }

    fn parse(markup: &str) -> Drawing {
        td_svg::parse(
            markup,
            &Budget::new(1 << 20).unwrap(),
            td_svg::Options::default(),
        )
        .unwrap()
    }

    /// A clip through a mask: a square drawn with a fifth corner on its
    /// top edge, which is not read as a rectangle.
    fn clipped() -> Drawing {
        parse(
            "<svg xmlns='http://www.w3.org/2000/svg' width='8' height='8'>\
             <clipPath id='c'><path d='M0 0H2H4V4H0Z'/></clipPath>\
             <rect width='8' height='8' clip-path='url(#c)'/></svg>",
        )
    }

    fn first_clip(drawing: &Drawing) -> Span {
        drawing
            .ops()
            .iter()
            .find_map(|op| match op {
                Op::Shape(shape) => Some(shape.clip),
                _ => None,
            })
            .unwrap()
    }

    fn whole(width: i32, height: i32) -> Region {
        Region {
            left: 0,
            top: 0,
            right: width,
            bottom: height,
        }
    }

    #[test]
    fn a_run_of_a_color_is_each_cell_as_cell_makes_it() {
        // Runs across, within and past a target from (1, 0) to (7, 6) and
        // a mask of varied cover from (2, 1) to (8, 5), over pixels that
        // hold something.
        let cover: Vec<u8> = (0..24u32).map(|i| (i * 37 % 256) as u8).collect();
        let m = Region {
            left: 2,
            top: 1,
            right: 8,
            bottom: 5,
        };
        let rect = Region {
            left: 1,
            top: 0,
            right: 7,
            bottom: 6,
        };
        let source = Source::Solid([40, 80, 120, 200]);
        let cancel = AtomicBool::new(false);
        for mask in [None, Some((&cover[..], m))] {
            for (alpha, opacity) in [(255, 255), (128, 200), (3, 90), (0, 255)] {
                for y in -1..7 {
                    for (x, len) in [(-3, 20), (0, 3), (5, 1), (6, 4), (2, 0)] {
                        let mut run = vec![17u8; 36 * 4];
                        let mut each = run.clone();
                        Sink::new(&mut run, rect, mask, &source, opacity, &cancel)
                            .solid(y, x, len, alpha);
                        let mut sink = Sink::new(&mut each, rect, mask, &source, opacity, &cancel);
                        for i in 0..len {
                            sink.cell(y, x + i as i32, alpha);
                        }
                        let masked = mask.is_some();
                        assert_eq!(run, each, "{masked} {alpha} {opacity} at {x}, {y} by {len}");
                        // A span of varied cover from the same place.
                        let covers: Vec<u8> = (0..len)
                            .map(|i| (u32::from(alpha) * (i % 5 + 1) / 5) as u8)
                            .collect();
                        let mut run = vec![17u8; 36 * 4];
                        let mut each = run.clone();
                        Sink::new(&mut run, rect, mask, &source, opacity, &cancel)
                            .span(y, x, &covers);
                        let mut sink = Sink::new(&mut each, rect, mask, &source, opacity, &cancel);
                        for (i, &cover) in covers.iter().enumerate() {
                            sink.cell(y, x + i as i32, cover);
                        }
                        assert_eq!(run, each, "span: {masked} {alpha} {opacity} at {x}, {y}");
                    }
                }
            }
        }
    }

    #[test]
    fn a_mask_reads_cancel_before_each_clip_shape() {
        // One use of two shapes: cancel set after the first's read is
        // found before the second is filled.
        let drawing = parse(
            "<svg xmlns='http://www.w3.org/2000/svg' width='8' height='8'>\
             <clipPath id='c'><rect width='4' height='8'/><rect x='4' width='4' height='8'/>\
             </clipPath><rect width='8' height='8' clip-path='url(#c)'/></svg>",
        );
        let term = Budget::new(16 << 20).unwrap();
        let mut work = u64::MAX;
        let cancel = AtomicBool::new(false);
        let mut painter =
            Painter::new(&drawing, &term, &mut work, &cancel, Affine::IDENTITY, 8).unwrap();
        let span = first_clip(&drawing);
        let (got, _) = tripped(None, Some(1), || painter.mask(span, whole(8, 8)));
        assert_eq!(got, Err(Error::Cancelled));
    }

    #[test]
    fn a_masks_uses_are_multiplied_reading_cancel_every_64_rows() {
        // Two uses each a rectangle of five corners, so masked.
        let drawing = parse(
            "<svg xmlns='http://www.w3.org/2000/svg' width='8' height='200'>\
             <clipPath id='a'><path d='M0 0H4H8V200H0Z'/></clipPath>\
             <clipPath id='b'><path d='M0 0H4H8V200H0Z'/></clipPath>\
             <g clip-path='url(#a)'><rect width='8' height='200' clip-path='url(#b)'/></g></svg>",
        );
        let term = Budget::new(16 << 20).unwrap();
        let mut work = u64::MAX;
        let cancel = AtomicBool::new(false);
        let mut painter =
            Painter::new(&drawing, &term, &mut work, &cancel, Affine::IDENTITY, 8).unwrap();
        let span = first_clip(&drawing);
        assert_eq!(drawing.clip_uses(span).len(), 2);
        // Set in the multiply's second row, found at its 65th.
        let (got, since) = tripped(Some(1), None, || painter.mask(span, whole(8, 200)));
        assert_eq!(got, Err(Error::Cancelled));
        assert_eq!(since, CANCEL_ROWS - 1);
    }

    #[test]
    fn a_fill_reads_cancel_every_64_rows_it_paints() {
        // A radial gradient of many stops, the costliest cells: set in
        // its second row, found at its 65th and the rest left unpainted.
        let drawing = parse(
            "<svg xmlns='http://www.w3.org/2000/svg' width='8' height='200'>\
             <radialGradient id='g'><stop offset='0'/><stop offset='0.5' stop-color='red'/>\
             <stop offset='1' stop-color='blue'/></radialGradient>\
             <rect width='8' height='200' fill='url(#g)'/></svg>",
        );
        let term = Budget::new(16 << 20).unwrap();
        let mut work = u64::MAX;
        let cancel = AtomicBool::new(false);
        let (got, since) = tripped(Some(1), None, || {
            paint(&drawing, 8, 200, &term, &mut work, &cancel).map(drop)
        });
        assert_eq!(got, Err(Error::Cancelled));
        assert_eq!(since, CANCEL_ROWS - 1);
        assert_eq!(term.used(), Budget::metadata_bytes());
    }

    #[test]
    fn a_stroke_reads_cancel_every_64_rows_it_paints() {
        // The last op a stroke, so a stop it did not report would leave a
        // part-painted picture to be returned whole.
        let drawing = parse(
            "<svg xmlns='http://www.w3.org/2000/svg' width='8' height='200'>\
             <path d='M4 0V200' fill='none' stroke='red' stroke-width='6'/></svg>",
        );
        let term = Budget::new(16 << 20).unwrap();
        let mut work = u64::MAX;
        let cancel = AtomicBool::new(false);
        let (got, since) = tripped(Some(1), None, || {
            paint(&drawing, 8, 200, &term, &mut work, &cancel).map(drop)
        });
        assert_eq!(got, Err(Error::Cancelled));
        assert_eq!(since, CANCEL_ROWS - 1);
        assert_eq!(term.used(), Budget::metadata_bytes());
    }

    #[test]
    fn a_mask_is_cancelled_as_it_is_made() {
        let drawing = clipped();
        let span = first_clip(&drawing);
        let term = Budget::new(16 << 20).unwrap();
        let mut work = u64::MAX;
        let cancel = AtomicBool::new(true);
        let mut painter =
            Painter::new(&drawing, &term, &mut work, &cancel, Affine::IDENTITY, 8).unwrap();
        assert_eq!(painter.mask(span, whole(8, 8)), Err(Error::Cancelled));
    }

    #[test]
    fn a_layer_is_composited_reading_cancel_every_64_rows() {
        let term = Budget::new(1 << 20).unwrap();
        let rect = whole(1, 200);
        let layer = Layer {
            rect,
            pixels: BudgetVec::filled(&term, 800, 255).unwrap(),
            opacity: 255,
        };
        let mut pixels = [0u8; 800];
        let cancel = AtomicBool::new(false);
        let (got, since) = tripped(Some(1), None, || {
            composite(&mut pixels, rect, &layer, &cancel)
        });
        assert_eq!(got, Err(Error::Cancelled));
        assert_eq!(since, CANCEL_ROWS - 1);
        // Rows 0 to 63 composited, and none from the 65th.
        assert!(pixels[..256].iter().all(|&b| b == 255));
        assert!(pixels[256..].iter().all(|&b| b == 0));
    }

    #[test]
    fn a_layer_is_cancelled_as_it_is_composited() {
        let term = Budget::new(1 << 20).unwrap();
        let rect = Region {
            left: 0,
            top: 0,
            right: 4,
            bottom: 4,
        };
        let layer = Layer {
            rect,
            pixels: BudgetVec::filled(&term, 64, 255).unwrap(),
            opacity: 255,
        };
        let mut pixels = [0u8; 64];
        let cancel = AtomicBool::new(true);
        assert_eq!(
            composite(&mut pixels, rect, &layer, &cancel),
            Err(Error::Cancelled)
        );
        assert!(pixels.iter().all(|&b| b == 0));
    }

    #[test]
    fn a_close_before_the_last_segment_is_no_rectangle() {
        // td-svg moves to a subpath's start after a close, so only a
        // drawing it did not make has a line straight after one.
        use td_svg::Segment::{Close, Line, Move};
        let corners = [Move((2.0, 2.0)), Line((10.0, 2.0))];
        let rest = [Line((10.0, 10.0)), Line((2.0, 10.0))];
        let early: Vec<_> = corners
            .iter()
            .chain(&[Close])
            .chain(&rest)
            .copied()
            .collect();
        assert_eq!(rectangle(&early, &Affine::IDENTITY), None);
        let last: Vec<_> = corners
            .iter()
            .chain(&rest)
            .chain(&[Close])
            .copied()
            .collect();
        assert_eq!(
            rectangle(&last, &Affine::IDENTITY),
            Some([2.0, 2.0, 10.0, 10.0])
        );
        // A map past f64, as nested scales can make: a corner at x = 0
        // is NaN there and one at 10 infinite, neither a rectangle.
        let past = Affine {
            a: f64::INFINITY,
            ..Affine::IDENTITY
        };
        let from_origin = [
            Move((0.0, 2.0)),
            Line((10.0, 2.0)),
            Line((10.0, 10.0)),
            Line((0.0, 10.0)),
        ];
        assert_eq!(rectangle(&from_origin, &past), None);
        assert_eq!(rectangle(&last, &past), None);
    }
}
