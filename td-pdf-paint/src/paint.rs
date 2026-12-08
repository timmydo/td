//! The painter (DESIGN.md, "The painter"): td-pdf's `Device` over td-coverage's
//! coverage rasterizer, compositing what it covers into a tile of
//! premultiplied pixels under a stack of clip masks and group layers.

use core::sync::atomic::{AtomicBool, Ordering};

use td_alloc::{Budget, BudgetVec, Charge};
use td_coverage::coverage::DEFAULT_FILL_WORK;
use td_coverage::coverage::{Affine, FillError, Rasterizer, Region, Rule, Segment, Spans, Work};
use td_coverage::stroke::{Cap, Join, Stroke};
use td_font::cff::Cff;
use td_font::sfnt::Font;
use td_pdf::{
    Area, Device, Error, Face, FillRule, Glyph, GlyphSource, Image, Line, LineCap, LineJoin,
    Matrix, Rgba, Segment as PdfSegment, Shading,
};

use crate::glyph::{self, Faces};
use crate::{Request, MAX_EDGES};

/// An open group's pixels, the opacity it is composited at, and how many
/// clips were pushed when it opened: those are applied once, when it is
/// composited, and not to what is drawn inside it.
struct Layer {
    pixels: BudgetVec<u8>,
    alpha: u32,
    base: usize,
}

/// How a path is covered.
enum Pen<'a> {
    Fill(Rule),
    Stroke(Stroke<'a>),
}

/// Work a covered cell costs: painted in one colour, sampled from an
/// image, or a shading worked out at it.
pub(crate) const CELL_WORK: u64 = 1;
pub(crate) const SAMPLE_WORK: u64 = 2;
pub(crate) const SHADE_WORK: u64 = 4;
/// Work a glyph costs before its outline: a program's table directory
/// read again and the glyph found; then a unit a point and a segment.
pub(crate) const GLYPH_WORK: u64 = 64;

/// The pixels a tile paints, its clips and its open groups.
struct Canvas<'p> {
    out: &'p mut [u8],
    width: usize,
    height: usize,
    budget: &'p Budget,
    work: u64,
    rasterizer: Rasterizer,
    /// The rasterizer's scratch at its bound, charged for the tile.
    _scratch: Charge,
    /// Clip masks, a byte a pixel; the first `clips` are pushed and the
    /// rest kept for reuse. Each is its path's coverage within the one
    /// below it, back to the innermost open group's `base`.
    masks: BudgetVec<BudgetVec<u8>>,
    clips: usize,
    /// Group layers; the first `groups` are open and the rest kept.
    layers: BudgetVec<Layer>,
    groups: usize,
    skipped: u32,
}

impl Canvas<'_> {
    fn skip(&mut self) {
        self.skipped = self.skipped.saturating_add(1);
    }

    fn area(&self) -> usize {
        self.width.saturating_mul(self.height)
    }

    fn region(&self) -> Region {
        Region {
            left: 0,
            top: 0,
            right: i32::try_from(self.width).unwrap_or(0),
            bottom: i32::try_from(self.height).unwrap_or(0),
        }
    }

    /// Spends `units` of the tile's work, or stops it.
    fn spend(&mut self, units: u64) -> Result<(), Error> {
        self.work = self.work.checked_sub(units).ok_or(Error::Work)?;
        Ok(())
    }

    /// The clips pushed when the innermost open group opened, or none.
    fn base(&self) -> usize {
        self.groups
            .checked_sub(1)
            .and_then(|open| self.layers.get(open))
            .map_or(0, |layer| layer.base)
    }

    /// Settles one cover: what td-coverage and the sink spent comes off the
    /// tile's work. Each was allowed all that was left, so the cover
    /// spends at most twice it; their sum past it, or the sink's
    /// allowance running out, stops the tile. A refusal of td-coverage's own
    /// (its edges, its own work or a point past its range) skips the
    /// primitive.
    fn settle(
        &mut self,
        result: Result<(), FillError>,
        given: u64,
        ui: u64,
        meter: &Meter,
    ) -> Result<bool, Error> {
        let spent = ui.saturating_add(meter.spent);
        if meter.short || spent > self.work {
            self.work = 0;
            return Err(Error::Work);
        }
        self.work -= spent;
        match result {
            Ok(()) => Ok(true),
            Err(FillError::Alloc) => Err(Error::Resources),
            Err(FillError::Work) if given < DEFAULT_FILL_WORK => Err(Error::Work),
            Err(FillError::Work | FillError::Edges | FillError::Size) => Ok(false),
        }
    }

    /// td-coverage's allowance for one cover, at most its own for one, and the
    /// sink's: each what is left of the tile's.
    fn allowances(&self, cost: u64) -> (u64, Meter) {
        (
            self.work.min(DEFAULT_FILL_WORK),
            Meter::new(self.work, cost),
        )
    }

    /// Covers `path` under `map` with `pen`, painting each covered cell
    /// in the colour `colour` gives it, at `cost` work a cell, into the
    /// pixels of the group open last (or the tile's) within the clips
    /// pushed inside it.
    fn cover(
        &mut self,
        path: impl IntoIterator<Item = Segment>,
        map: &Affine,
        pen: &Pen<'_>,
        cost: u64,
        colour: &dyn Fn(i32, i32) -> Option<[u32; 4]>,
    ) -> Result<(), Error> {
        let region = self.region();
        let (given, meter) = self.allowances(cost);
        let base = self.base();
        let clip = (self.clips > base)
            .then(|| top(&self.masks, self.clips))
            .flatten();
        let pixels: &mut [u8] = match self.groups.checked_sub(1) {
            Some(open) => match self.layers.get_mut(open) {
                Some(layer) => &mut layer.pixels,
                None => return Err(Error::Resources),
            },
            None => &mut *self.out,
        };
        let mut sink = Paint {
            pixels,
            width: self.width,
            clip,
            colour,
            meter,
        };
        let (result, ui) = rasterize(
            &mut self.rasterizer,
            self.budget,
            given,
            path,
            map,
            pen,
            region,
            &mut sink,
        );
        let meter = sink.meter;
        if !self.settle(result, given, ui, &meter)? {
            self.skip();
        }
        Ok(())
    }

    /// Strokes `path` with `line`'s pen, or skips it where its map
    /// flattens the plane.
    fn stroke(
        &mut self,
        path: impl IntoIterator<Item = Segment>,
        map: &Affine,
        line: &Line<'_>,
        dashes: &[f32],
        cost: u64,
        colour: &dyn Fn(i32, i32) -> Option<[u32; 4]>,
    ) -> Result<(), Error> {
        match pen(line, map, dashes) {
            Some(stroke) => self.cover(path, map, &Pen::Stroke(stroke), cost, colour),
            None => {
                self.skip();
                Ok(())
            }
        }
    }

    /// Pushes the inside of `path` under `map`, within the clip already
    /// pushed inside the innermost open group, as the next clip. A path
    /// the rasterizer refuses is skipped and its clip pushed as the one
    /// it is within. Clearing the mask is a unit of work a pixel.
    fn push_mask(
        &mut self,
        path: impl IntoIterator<Item = Segment>,
        map: &Affine,
        rule: Rule,
    ) -> Result<(), Error> {
        let area = self.area();
        self.spend(area as u64)?;
        if self.masks.len() <= self.clips {
            let mask = BudgetVec::filled(self.budget, area, 0)?;
            self.masks.try_push(mask)?;
        }
        let region = self.region();
        let (given, meter) = self.allowances(CELL_WORK);
        let base = self.base();
        let (pushed, rest) = self.masks.split_at_mut(self.clips);
        let parent = (pushed.len() > base)
            .then(|| pushed.last().map(|mask| mask.as_slice()))
            .flatten();
        let Some(mask) = rest.first_mut() else {
            return Err(Error::Resources);
        };
        mask.fill(0);
        let mut sink = Cover {
            mask,
            width: self.width,
            parent,
            meter,
        };
        let (result, ui) = rasterize(
            &mut self.rasterizer,
            self.budget,
            given,
            path,
            map,
            &Pen::Fill(rule),
            region,
            &mut sink,
        );
        let meter = sink.meter;
        let refused = !self.settle(result, given, ui, &meter)?;
        if refused {
            // The clip it is within, which the work of clearing paid for:
            // the one below it in this group, or none.
            let (pushed, rest) = self.masks.split_at_mut(self.clips);
            match (
                pushed.last().filter(|_| self.clips > base),
                rest.first_mut(),
            ) {
                (Some(parent), Some(mask)) => mask.copy_from_slice(parent),
                (None, Some(mask)) => mask.fill(255),
                _ => {}
            }
            self.skip();
        }
        self.clips += 1;
        Ok(())
    }

    /// Pushes the clip already pushed inside the innermost open group,
    /// or none, again as the next: clipping that clips nothing more.
    fn push_within(&mut self) -> Result<(), Error> {
        let area = self.area();
        self.spend(area as u64)?;
        if self.masks.len() <= self.clips {
            let mask = BudgetVec::filled(self.budget, area, 0)?;
            self.masks.try_push(mask)?;
        }
        let base = self.base();
        let (pushed, rest) = self.masks.split_at_mut(self.clips);
        match (
            pushed.last().filter(|_| self.clips > base),
            rest.first_mut(),
        ) {
            (Some(parent), Some(mask)) => mask.copy_from_slice(parent),
            (None, Some(mask)) => mask.fill(255),
            _ => return Err(Error::Resources),
        }
        self.clips += 1;
        Ok(())
    }

    /// Opens a group: a transparent layer, its clearing and its
    /// compositing paid for now so that closing it cannot fail.
    fn begin_group(&mut self, alpha: f32) -> Result<(), Error> {
        let area = self.area() as u64;
        self.spend(area.saturating_mul(2))?;
        if self.layers.len() <= self.groups {
            let pixels = BudgetVec::filled(self.budget, self.out.len(), 0)?;
            let layer = Layer {
                pixels,
                alpha: 0,
                base: 0,
            };
            self.layers.try_push(layer)?;
        }
        let clips = self.clips;
        let Some(layer) = self.layers.get_mut(self.groups) else {
            return Err(Error::Resources);
        };
        layer.pixels.fill(0);
        layer.alpha = (alpha.clamp(0.0, 1.0) * 255.0 + 0.5) as u32;
        layer.base = clips;
        self.groups += 1;
        Ok(())
    }

    /// Composites the group open last over the layer or tile below it,
    /// at its alpha within the clips pushed when it opened; `skip` drops
    /// it unpainted, as a tile being stopped does.
    fn end_group(&mut self, skip: bool) {
        let Some(index) = self.groups.checked_sub(1) else {
            return;
        };
        self.groups = index;
        let (below, rest) = self.layers.split_at_mut(index);
        let Some(layer) = rest.first() else {
            return;
        };
        if skip || layer.alpha == 0 {
            return;
        }
        let outer_base = below.last().map_or(0, |parent| parent.base);
        let clip = (self.clips > outer_base)
            .then(|| top(&self.masks, self.clips))
            .flatten();
        let target: &mut [u8] = match below.last_mut() {
            Some(parent) => &mut parent.pixels,
            None => &mut *self.out,
        };
        let pairs = target
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(layer.pixels.as_chunks::<4>().0)
            .enumerate();
        for (at, (pixel, source)) in pairs {
            let [b, g, r, a] = source.map(u32::from);
            if a == 0 {
                continue;
            }
            let cover = match clip {
                Some(mask) => mul(layer.alpha, mask.get(at).map_or(0, |&m| u32::from(m))),
                None => layer.alpha,
            };
            blend(pixel, [b, g, r, a], cover);
        }
    }
}

pub(crate) struct Painter<'p, 'f> {
    canvas: Canvas<'p>,
    /// Default user space onto the tile's pixels.
    device: Matrix,
    faces: &'p Faces<'f>,
    cancel: &'p AtomicBool,
    outline: glyph::Glyph,
    /// A glyph's path in user space.
    path: BudgetVec<Segment>,
    /// The outlines clipping text adds, in the tile's pixels, until it
    /// pushes them.
    text_clip: BudgetVec<Segment>,
    dashes: BudgetVec<f32>,
    /// Whether a glyph joining the text clip was skipped since it was
    /// last pushed.
    clip_lost: bool,
}

impl<'p, 'f> Painter<'p, 'f> {
    pub(crate) fn new(
        request: &Request<'p, 'f>,
        device: Matrix,
        out: &'p mut [u8],
    ) -> Result<Self, Error> {
        let budget = request.budget;
        let rasterizer = Rasterizer::new().with_edge_limit(MAX_EDGES);
        let scratch = budget.charge(rasterizer.scratch_bound(request.tile.width))?;
        Ok(Self {
            canvas: Canvas {
                out,
                width: request.tile.width,
                height: request.tile.height,
                budget,
                work: request.work,
                rasterizer,
                _scratch: scratch,
                masks: BudgetVec::new(budget)?,
                clips: 0,
                layers: BudgetVec::new(budget)?,
                groups: 0,
                skipped: 0,
            },
            device,
            faces: request.faces,
            cancel: request.cancel,
            outline: glyph::outline(budget)?,
            path: BudgetVec::new(budget)?,
            text_clip: BudgetVec::new(budget)?,
            dashes: BudgetVec::new(budget)?,
            clip_lost: false,
        })
    }

    pub(crate) fn skipped(&self) -> u32 {
        self.canvas.skipped
    }

    fn cancelled(&self) -> Result<(), Error> {
        match self.cancel.load(Ordering::Relaxed) {
            true => Err(Error::Cancelled),
            false => Ok(()),
        }
    }

    /// `transform` then the tile's own map.
    fn map(&self, transform: &Matrix) -> Affine {
        affine(&transform.then(&self.device))
    }

    /// `dash` as td-coverage takes it, in `self.dashes`: solid where any length
    /// is negative or not finite.
    fn dashes(&mut self, dash: &[f64]) -> Result<(), Error> {
        self.dashes.clear();
        // In f32 too: a finite length past its range is no length.
        if dash.iter().all(|&d| (d as f32).is_finite() && d >= 0.0) {
            for &length in dash {
                self.dashes.try_push(length as f32)?;
            }
        }
        Ok(())
    }

    /// The glyph's outline as a path in user space, in `self.path`; false
    /// where it has none to draw.
    fn glyph_path(&mut self, glyph: &Glyph<'_>) -> Result<bool, Error> {
        self.path.clear();
        if !matches!(
            glyph.source,
            GlyphSource::Played | GlyphSource::Face { scalar: None, .. }
        ) {
            // Reading the program's directory and the glyph's header.
            self.canvas.spend(GLYPH_WORK)?;
        }
        let read = match glyph.source {
            GlyphSource::TrueType { program, glyph: id } => match Font::parse_program(program) {
                Ok(font) => outline(&font, id, &mut self.outline),
                Err(_) => Read::Skipped,
            },
            GlyphSource::Cff { program, glyph: id } => {
                // Parsing the program and reading the glyph's DICTs, at
                // their bound.
                self.canvas.spend(u64::from(td_font::cff::READ_WORK))?;
                let mut operations = 0;
                let read = cff_path(program, id, &glyph.em, &mut self.path, &mut operations);
                // Its charstring's run and the segments it pushed are paid
                // for, whether it read or not.
                self.canvas
                    .spend(u64::from(operations) + self.path.len() as u64)?;
                if matches!(read, Read::Skipped) {
                    // What a glyph refused partway handed over goes.
                    self.path.clear();
                }
                read
            }
            GlyphSource::Face {
                face,
                scalar: Some(scalar),
            } => match self.faces.get(face) {
                Some(font) => match font.glyph(scalar) {
                    Some(id) => outline(font, id, &mut self.outline),
                    None => Read::Skipped,
                },
                None => Read::Skipped,
            },
            GlyphSource::Face { scalar: None, .. } | GlyphSource::Played => return Ok(false),
        };
        match read {
            Read::Refused => Err(Error::Resources),
            Read::Skipped => {
                self.canvas.skip();
                self.clip_lost |= glyph.clip;
                Ok(false)
            }
            Read::Units(units) => {
                self.canvas.spend(self.outline.points().len() as u64)?;
                glyph::path(&self.outline, units, &glyph.em, &mut self.path)?;
                self.canvas.spend(self.path.len() as u64)?;
                Ok(!self.path.is_empty())
            }
            Read::Path => {
                // A segment twice, with the push paid above, as a
                // TrueType outline's point and segment are.
                self.canvas.spend(self.path.len() as u64)?;
                Ok(!self.path.is_empty())
            }
        }
    }
}

/// A CFF glyph's outline into `path`, mapped by its `FontMatrix` and then
/// `em`, its run's operations added to `operations`.
fn cff_path(
    program: &[u8],
    id: u16,
    em: &Matrix,
    path: &mut BudgetVec<Segment>,
    operations: &mut u32,
) -> Read {
    let Ok(font) = Cff::parse(program) else {
        return Read::Skipped;
    };
    let Ok([a, b, c, d, e, f]) = font.glyph_matrix(id) else {
        return Read::Skipped;
    };
    let map = Matrix { a, b, c, d, e, f }.then(em);
    if !map.is_finite() {
        return Read::Skipped;
    }
    match font.outline_counted(id, &mut glyph::Cubic { path, map }, operations) {
        Ok(()) => Read::Path,
        Err(td_font::sfnt::Error::Refused(_)) => Read::Refused,
        Err(_) => Read::Skipped,
    }
}

/// What reading a glyph's outline came to.
enum Read {
    /// Read, at so many units to the em.
    Units(u16),
    /// Read straight into the path (a CFF glyph's).
    Path,
    /// Its storage refused: the tile's budget.
    Refused,
    /// The program or the glyph does not read.
    Skipped,
}

fn outline(font: &Font<'_>, id: u16, into: &mut glyph::Glyph) -> Read {
    match font.outline(id, into) {
        Ok(()) => Read::Units(font.units_per_em()),
        Err(td_font::sfnt::Error::Refused(_)) => Read::Refused,
        Err(_) => Read::Skipped,
    }
}

/// The clip mask pushed last of the first `clips`, if any.
fn top(masks: &BudgetVec<BudgetVec<u8>>, clips: usize) -> Option<&[u8]> {
    clips
        .checked_sub(1)
        .and_then(|index| masks.get(index))
        .map(|mask| mask.as_slice())
}

/// Runs one fill or stroke within `given` of td-coverage's units: its result,
/// and the units it spent.
#[allow(clippy::too_many_arguments)]
fn rasterize(
    rasterizer: &mut Rasterizer,
    budget: &Budget,
    given: u64,
    path: impl IntoIterator<Item = Segment>,
    map: &Affine,
    pen: &Pen<'_>,
    region: Region,
    sink: &mut impl Spans,
) -> (Result<(), FillError>, u64) {
    let mut units = Work::new(given);
    let result = match pen {
        Pen::Fill(rule) => rasterizer.fill(budget, path, map, *rule, region, &mut units, sink),
        Pen::Stroke(stroke) => {
            rasterizer.stroke(budget, path, map, stroke, region, &mut units, sink)
        }
    };
    (result, given.saturating_sub(units.left()))
}

fn affine(m: &Matrix) -> Affine {
    Affine {
        a: m.a,
        b: m.b,
        c: m.c,
        d: m.d,
        e: m.e,
        f: m.f,
    }
}

/// The inverse of `m`, if it has one.
fn invert(m: &Matrix) -> Option<Matrix> {
    let det = m.a * m.d - m.b * m.c;
    if det == 0.0 || !det.is_finite() {
        return None;
    }
    let inverse = Matrix {
        a: m.d / det,
        b: -m.b / det,
        c: -m.c / det,
        d: m.a / det,
        e: (m.c * m.f - m.d * m.e) / det,
        f: (m.b * m.e - m.a * m.f) / det,
    };
    inverse.is_finite().then_some(inverse)
}

fn segments(path: &[PdfSegment]) -> impl Iterator<Item = Segment> + '_ {
    let p = |x: f64, y: f64| (x as f32, y as f32);
    path.iter().map(move |segment| match *segment {
        PdfSegment::Move(x, y) => Segment::Move(p(x, y)),
        PdfSegment::Line(x, y) => Segment::Line(p(x, y)),
        PdfSegment::Curve(x1, y1, x2, y2, x, y) => Segment::Cubic(p(x1, y1), p(x2, y2), p(x, y)),
        PdfSegment::Close => Segment::Close,
    })
}

fn rule(rule: FillRule) -> Rule {
    match rule {
        FillRule::NonZero => Rule::NonZero,
        FillRule::EvenOdd => Rule::EvenOdd,
    }
}

/// `line`'s pen, its dashes `dashes`, under `map`: a width of zero is
/// one pixel wide (ISO 32000-2 §8.4.3.2). None where the map flattens
/// the plane.
fn pen<'d>(line: &Line<'_>, map: &Affine, dashes: &'d [f32]) -> Option<Stroke<'d>> {
    let width = if line.width > 0.0 {
        line.width
    } else {
        let stretch = td_math::f64::sqrt((map.a * map.d - map.b * map.c).abs());
        if !(stretch > 0.0 && stretch.is_finite()) {
            return None;
        }
        1.0 / stretch
    };
    Some(Stroke {
        width,
        join: match line.join {
            LineJoin::Miter => Join::Miter,
            LineJoin::Round => Join::Round,
            LineJoin::Bevel => Join::Bevel,
        },
        cap: match line.cap {
            LineCap::Butt => Cap::Butt,
            LineCap::Round => Cap::Round,
            LineCap::Square => Cap::Square,
        },
        miter_limit: line.miter_limit.max(1.0),
        dashes,
        dash_offset: if line.dash_phase.is_finite() {
            line.dash_phase
        } else {
            0.0
        },
    })
}

/// A colour premultiplied, blue, green, red and alpha in 0..=255; none
/// where it covers nothing.
fn premultiply(colour: Rgba) -> Option<[u32; 4]> {
    let level = |v: f32| (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u32;
    let a = level(colour.a);
    if a == 0 {
        return None;
    }
    // Each channel held to 0..=1 before the alpha, so none passes it.
    let alpha = colour.a.clamp(0.0, 1.0);
    let channel = |v: f32| level(v.clamp(0.0, 1.0) * alpha).min(a);
    Some([channel(colour.b), channel(colour.g), channel(colour.r), a])
}

/// `x * y / 255`, rounded.
fn mul(x: u32, y: u32) -> u32 {
    let t = x * y + 128;
    (t + (t >> 8)) >> 8
}

/// `source`, premultiplied, at `cover` (0..=255) over `pixel`'s four
/// bytes.
fn blend(pixel: &mut [u8], source: [u32; 4], cover: u32) {
    let alpha = mul(source[3], cover);
    if alpha == 0 {
        return;
    }
    let keep = 255 - alpha;
    for (byte, channel) in pixel.iter_mut().zip(source) {
        *byte = (mul(channel, cover) + mul(u32::from(*byte), keep)).min(255) as u8;
    }
}

/// A sink's allowance of work: `cost` a cell td-coverage reports, whatever
/// the clip, until `left` runs out, when it is `short` and paints no
/// more.
struct Meter {
    left: u64,
    cost: u64,
    spent: u64,
    short: bool,
}

impl Meter {
    fn new(left: u64, cost: u64) -> Self {
        Self {
            left,
            cost,
            spent: 0,
            short: false,
        }
    }

    /// Pays for one cell; false once the allowance is spent.
    fn pay(&mut self) -> bool {
        if self.short || self.left < self.cost {
            self.short = true;
            return false;
        }
        self.left -= self.cost;
        self.spent += self.cost;
        true
    }
}

/// Paints each covered cell in the colour `colour` gives it, at its
/// coverage within the clip.
struct Paint<'s, 'c> {
    pixels: &'s mut [u8],
    width: usize,
    clip: Option<&'s [u8]>,
    colour: &'c dyn Fn(i32, i32) -> Option<[u32; 4]>,
    meter: Meter,
}

impl Paint<'_, '_> {
    fn cell(&mut self, y: i32, x: i32, alpha: u8) {
        if !self.meter.pay() {
            return;
        }
        let (Ok(row), Ok(column)) = (usize::try_from(y), usize::try_from(x)) else {
            return;
        };
        let at = row * self.width + column;
        let clip = match self.clip {
            Some(mask) => match mask.get(at) {
                Some(&level) => u32::from(level),
                None => return,
            },
            None => 255,
        };
        let cover = mul(u32::from(alpha), clip);
        if cover == 0 {
            return;
        }
        let Some(source) = (self.colour)(x, y) else {
            return;
        };
        if let Some(pixel) = self.pixels.get_mut(at * 4..at * 4 + 4) {
            blend(pixel, source, cover);
        }
    }
}

impl Spans for Paint<'_, '_> {
    fn span(&mut self, y: i32, x: i32, alpha: &[u8]) {
        for (i, &a) in alpha.iter().enumerate() {
            if self.meter.short {
                return;
            }
            self.cell(y, x.saturating_add(i as i32), a);
        }
    }

    fn solid(&mut self, y: i32, x: i32, len: u32, alpha: u8) {
        for i in 0..len {
            if self.meter.short {
                return;
            }
            self.cell(y, x.saturating_add(i as i32), alpha);
        }
    }
}

/// Writes each covered cell's coverage, within the parent clip, into a
/// mask.
struct Cover<'s> {
    mask: &'s mut [u8],
    width: usize,
    parent: Option<&'s [u8]>,
    meter: Meter,
}

impl Cover<'_> {
    fn cell(&mut self, y: i32, x: i32, alpha: u8) {
        if !self.meter.pay() {
            return;
        }
        let (Ok(row), Ok(column)) = (usize::try_from(y), usize::try_from(x)) else {
            return;
        };
        let at = row * self.width + column;
        let parent = match self.parent {
            Some(mask) => mask.get(at).copied().unwrap_or(0),
            None => 255,
        };
        if let Some(cell) = self.mask.get_mut(at) {
            *cell = mul(u32::from(alpha), u32::from(parent)) as u8;
        }
    }
}

impl Spans for Cover<'_> {
    fn span(&mut self, y: i32, x: i32, alpha: &[u8]) {
        for (i, &a) in alpha.iter().enumerate() {
            if self.meter.short {
                return;
            }
            self.cell(y, x.saturating_add(i as i32), a);
        }
    }

    fn solid(&mut self, y: i32, x: i32, len: u32, alpha: u8) {
        for i in 0..len {
            if self.meter.short {
                return;
            }
            self.cell(y, x.saturating_add(i as i32), alpha);
        }
    }
}

/// The unit square an image is drawn over.
const UNIT: &[Segment] = &[
    Segment::Move((0.0, 0.0)),
    Segment::Line((1.0, 0.0)),
    Segment::Line((1.0, 1.0)),
    Segment::Line((0.0, 1.0)),
    Segment::Close,
];

impl Device for Painter<'_, '_> {
    fn fill(
        &mut self,
        path: &[PdfSegment],
        fill: FillRule,
        transform: &Matrix,
        colour: Rgba,
    ) -> Result<(), Error> {
        self.cancelled()?;
        let Some(source) = premultiply(colour) else {
            return Ok(());
        };
        let map = self.map(transform);
        let pen = Pen::Fill(rule(fill));
        let paint = |_, _| Some(source);
        self.canvas
            .cover(segments(path), &map, &pen, CELL_WORK, &paint)
    }

    fn stroke(
        &mut self,
        path: &[PdfSegment],
        line: &Line<'_>,
        transform: &Matrix,
        colour: Rgba,
    ) -> Result<(), Error> {
        self.cancelled()?;
        let Some(source) = premultiply(colour) else {
            return Ok(());
        };
        let map = self.map(transform);
        self.dashes(line.dash)?;
        let paint = |_, _| Some(source);
        self.canvas
            .stroke(segments(path), &map, line, &self.dashes, CELL_WORK, &paint)
    }

    fn push_clip(
        &mut self,
        path: &[PdfSegment],
        fill: FillRule,
        transform: &Matrix,
    ) -> Result<(), Error> {
        self.cancelled()?;
        let map = self.map(transform);
        self.canvas.push_mask(segments(path), &map, rule(fill))
    }

    fn pop_clip(&mut self) -> Result<(), Error> {
        self.canvas.clips = self.canvas.clips.saturating_sub(1);
        Ok(())
    }

    fn image(&mut self, image: &Image<'_>, transform: &Matrix) -> Result<(), Error> {
        self.cancelled()?;
        if image.width == 0 || image.height == 0 {
            return Ok(());
        }
        let whole = image
            .width
            .checked_mul(image.height)
            .and_then(|n| n.checked_mul(4));
        let full = transform.then(&self.device);
        let (Some(inverse), true) = (invert(&full), whole == Some(image.rgba.len())) else {
            self.canvas.skip();
            return Ok(());
        };
        let (w, h) = (image.width as f64, image.height as f64);
        let (last_column, last_row) = (image.width - 1, image.height - 1);
        // Nearest the pixel's centre, the image's top row along y = 1.
        let sample = |x: i32, y: i32| {
            let (u, v) = inverse.apply(f64::from(x) + 0.5, f64::from(y) + 0.5);
            let column = (td_math::f64::floor(u * w).max(0.0) as usize).min(last_column);
            let row = (td_math::f64::floor((1.0 - v) * h).max(0.0) as usize).min(last_row);
            let at = (row * image.width + column) * 4;
            let rgba = image.rgba.get(at..at + 4)?;
            let [r, g, b, a] = [0, 1, 2, 3].map(|i| u32::from(rgba.get(i).copied().unwrap_or(0)));
            (a != 0).then_some([mul(b, a), mul(g, a), mul(r, a), a])
        };
        let pen = Pen::Fill(Rule::NonZero);
        let map = affine(&full);
        self.canvas
            .cover(UNIT.iter().copied(), &map, &pen, SAMPLE_WORK, &sample)
    }

    fn glyph(&mut self, glyph: &Glyph<'_>) -> Result<(), Error> {
        self.cancelled()?;
        // Only what paints or clips reads the glyph's outline.
        let fill = glyph.fill.and_then(premultiply);
        let stroke = glyph
            .stroke
            .and_then(|(colour, line)| Some((premultiply(colour)?, line)));
        if fill.is_none() && stroke.is_none() && !glyph.clip {
            return Ok(());
        }
        if !self.glyph_path(glyph)? {
            return Ok(());
        }
        let map = self.map(&glyph.ctm);
        if let Some(source) = fill {
            let pen = Pen::Fill(Rule::NonZero);
            let paint = |_, _| Some(source);
            self.canvas
                .cover(self.path.iter().copied(), &map, &pen, CELL_WORK, &paint)?;
        }
        if let Some((source, line)) = stroke {
            self.dashes(line.dash)?;
            let paint = |_, _| Some(source);
            let path = self.path.iter().copied();
            self.canvas
                .stroke(path, &map, &line, &self.dashes, CELL_WORK, &paint)?;
        }
        if glyph.clip {
            let place = |(x, y): (f32, f32)| {
                let (x, y) = (f64::from(x), f64::from(y));
                (
                    (map.a * x + map.c * y + map.e) as f32,
                    (map.b * x + map.d * y + map.f) as f32,
                )
            };
            for segment in self.path.iter() {
                self.text_clip.try_push(match *segment {
                    Segment::Move(p) => Segment::Move(place(p)),
                    Segment::Line(p) => Segment::Line(place(p)),
                    Segment::Quad(c, p) => Segment::Quad(place(c), place(p)),
                    Segment::Cubic(c1, c2, p) => Segment::Cubic(place(c1), place(c2), place(p)),
                    Segment::Close => Segment::Close,
                })?;
            }
        }
        Ok(())
    }

    fn push_text_clip(&mut self) -> Result<(), Error> {
        self.cancelled()?;
        // Glyphs skipped, not drawn, clip nothing away: with none read, the
        // text pushes the clip it is within, as a refused clip path does.
        let lost = core::mem::take(&mut self.clip_lost);
        let result = if lost && self.text_clip.is_empty() {
            self.canvas.push_within()
        } else {
            self.canvas.push_mask(
                self.text_clip.iter().copied(),
                &Affine::IDENTITY,
                Rule::NonZero,
            )
        };
        self.text_clip.clear();
        result
    }

    fn begin_group(
        &mut self,
        _bbox: Option<[f64; 4]>,
        _transform: &Matrix,
        alpha: f32,
    ) -> Result<(), Error> {
        self.cancelled()?;
        self.canvas.begin_group(alpha)
    }

    fn end_group(&mut self) -> Result<(), Error> {
        let stopped = self.cancel.load(Ordering::Relaxed);
        self.canvas.end_group(stopped);
        Ok(())
    }

    fn shade(&mut self, area: Area<'_>, shading: &Shading<'_>) -> Result<(), Error> {
        self.cancelled()?;
        let Some(inverse) = invert(&shading.transform.then(&self.device)) else {
            self.canvas.skip();
            return Ok(());
        };
        let colour = |x: i32, y: i32| {
            let (u, v) = inverse.apply(f64::from(x) + 0.5, f64::from(y) + 0.5);
            let (kind, extend, stops) = (&shading.kind, shading.extend, shading.stops);
            premultiply(crate::shade::colour(kind, extend, stops, u, v)?)
        };
        match area {
            Area::Clip => {
                let (w, h) = (self.canvas.width as f32, self.canvas.height as f32);
                let tile = [
                    Segment::Move((0.0, 0.0)),
                    Segment::Line((w, 0.0)),
                    Segment::Line((w, h)),
                    Segment::Line((0.0, h)),
                    Segment::Close,
                ];
                let pen = Pen::Fill(Rule::NonZero);
                self.canvas
                    .cover(tile, &Affine::IDENTITY, &pen, SHADE_WORK, &colour)
            }
            Area::Fill(path, fill, transform) => {
                let map = self.map(transform);
                let pen = Pen::Fill(rule(fill));
                self.canvas
                    .cover(segments(path), &map, &pen, SHADE_WORK, &colour)
            }
            Area::Stroke(path, line, transform) => {
                let map = self.map(transform);
                self.dashes(line.dash)?;
                self.canvas.stroke(
                    segments(path),
                    &map,
                    line,
                    &self.dashes,
                    SHADE_WORK,
                    &colour,
                )
            }
        }
    }

    fn advance(&mut self, face: Face, scalar: char) -> f64 {
        self.faces.advance(face, scalar)
    }
}
