//! Strokes: the shape a pen of a width sweeps along a path, with its
//! joins, caps and dashes, filled nonzero through `coverage`'s
//! accumulator on cells `FINE` times finer each way. Only td-coverage has
//! this file: td-compositor and td-recipe-eval mount `coverage` alone,
//! and reach none of it.

use crate::coverage::{
    Affine, Cells, ClipRect, FillError, Flattener, Rasterizer, Region, Segment, Spans, Work,
    MAX_FINE, MAX_SPLITS, RETAINED_EDGES,
};
use td_std::vec::Vec;

/// How a stroke turns at a vertex between two segments.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Join {
    Miter,
    Round,
    Bevel,
}

/// How an open subpath, or a dash, ends.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Cap {
    Butt,
    Round,
    Square,
}

/// A pen, in the path's own units.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Stroke<'a> {
    /// Finite and not negative; a stroke of no width draws nothing.
    pub width: f64,
    pub join: Join,
    pub cap: Cap,
    /// Finite and at least 1: the longest miter, as a multiple of the
    /// width, before a miter join is a bevel.
    pub miter_limit: f64,
    /// Dash and gap lengths, each finite and not negative, repeated
    /// twice if odd in number; none, or a sum of 0, is solid.
    pub dashes: &'a [f32],
    /// Finite: how far into the pattern each subpath starts.
    pub dash_offset: f64,
}

/// Cells to a pixel each way: a stroke's pieces overlap, and each fine
/// cell is folded on its own before a pixel takes their mean.
const FINE: usize = MAX_FINE;
/// How far an arc's or a curve's chord may stray from it, in pixels.
const TOLERANCE: f64 = 1.0 / 32.0;
/// Halvings of a quarter arc at most. A piece halved this often spans
/// 2⁻⁵⁰ of a turn, whose chord is under a thirty-second of a pixel for
/// any radius below 2⁴² pixels; past it a piece is its chord.
const MAX_ARC_DEPTH: u32 = 48;
/// Steps a curve piece is flattened into at most; one with more is
/// halved.
const MAX_PIECE_STEPS: u64 = 4096;
/// Work an edge costs as it is made, besides its rows: making, keeping
/// and sweeping one takes about as long as eight cells resolved, so
/// strokes of many short edges spend their work as fast as others.
const EDGE_WORK: u64 = 8;
/// Work a segment costs as it is read and walked, a turn besides, and
/// a curve's set-up (its tangents, device points and steps) besides
/// that: as long as their units of other work take.
const SEGMENT_WORK: u64 = 3;
const TURN_WORK: u64 = 1;
const CURVE_WORK: u64 = 10;
/// An arc piece placed, measured and tested against the region.
const ARC_WORK: u64 = 3;
/// A curve piece tested against the region, and halved.
const PIECE_WORK: u64 = 2;
/// A pattern wrapped past a skipped length, its remainder taken: the
/// exact remainder of a length many periods long takes as long as a
/// segment.
const WRAP_WORK: u64 = 3;
/// A dash pattern whose period is under this many pixels, under the
/// map's stretch, is drawn solid at the coverage its dashes average.
const FINEST_PERIOD: f64 = 0.25;
/// Room for held dots kept between strokes, as for edges.
const RETAINED_DOTS: usize = RETAINED_EDGES / 4;

type P = (f64, f64);

fn add(p: P, q: P) -> P {
    (p.0 + q.0, p.1 + q.1)
}

fn sub(p: P, q: P) -> P {
    (p.0 - q.0, p.1 - q.1)
}

fn mul(p: P, k: f64) -> P {
    (p.0 * k, p.1 * k)
}

fn dot(p: P, q: P) -> f64 {
    p.0 * q.0 + p.1 * q.1
}

fn cross(p: P, q: P) -> f64 {
    p.0 * q.1 - p.1 * q.0
}

/// A quarter turn counterclockwise, with y up: the pen's left.
fn left(p: P) -> P {
    (-p.1, p.0)
}

/// A quarter turn clockwise.
fn right(p: P) -> P {
    (p.1, -p.0)
}

/// A length in the path's units, whose points are f32s and points
/// between them, so its square stays finite; `hypot` costs a stroke of
/// short segments several times more.
fn norm(p: P) -> f64 {
    crate::math::sqrt(dot(p, p))
}

fn unit(p: P) -> Option<P> {
    let length = norm(p);
    (length > 0.0 && length.is_finite()).then(|| (p.0 / length, p.1 / length))
}

/// Whether device points all lie past one side of the region, grown by
/// `margin`: a closed shape there winds none of its cells.
fn misses(points: &[P], (width, height): P, margin: f64) -> bool {
    let (mut low, mut high) = (
        (f64::INFINITY, f64::INFINITY),
        (f64::NEG_INFINITY, f64::NEG_INFINITY),
    );
    for &(x, y) in points {
        low = (low.0.min(x), low.1.min(y));
        high = (high.0.max(x), high.1.max(y));
    }
    high.1 + margin <= 0.0
        || low.1 - margin >= height
        || low.0 - margin >= width
        || high.0 + margin <= 0.0
}

/// Whether `t` lies within the turn from `a` to `b`, of under a quarter
/// turn and not none.
fn between(a: P, t: P, b: P) -> bool {
    let s = cross(a, b);
    s != 0.0
        && dot(a, b) > 0.0
        && dot(a, t) > 0.0
        && cross(a, t) * s >= 0.0
        && cross(t, b) * s >= 0.0
}

/// The part of a device line within the region grown by `margin`, as
/// the parameters it enters and leaves at (Liang and Barsky), if any.
fn clip((a, b): (P, P), (width, height): P, margin: f64) -> Option<(f64, f64)> {
    let d = sub(b, a);
    let (mut enter, mut leave) = (0.0f64, 1.0f64);
    for (p, q) in [
        (-d.0, a.0 + margin),
        (d.0, width + margin - a.0),
        (-d.1, a.1 + margin),
        (d.1, height + margin - a.1),
    ] {
        if p == 0.0 {
            if q < 0.0 {
                return None;
            }
        } else {
            let r = q / p;
            if p < 0.0 {
                enter = enter.max(r);
            } else {
                leave = leave.min(r);
            }
        }
    }
    (enter < leave).then_some((enter, leave))
}

/// A cubic's start and end tangents, unless it has no length.
fn tangents([p0, p1, p2, p3]: [P; 4]) -> Option<(P, P)> {
    let ahead = [sub(p1, p0), sub(p2, p0), sub(p3, p0)];
    let behind = [sub(p3, p2), sub(p3, p1), sub(p3, p0)];
    Some((
        ahead.into_iter().find_map(unit)?,
        behind.into_iter().find_map(unit)?,
    ))
}

/// Wang's bound on fine device points: n steps stray at most 3/4 of the
/// larger second difference over n², `TOLERANCE` pixels at n =
/// √(24 m) for m in pixels; rounded up to a power of two, so halving a
/// curve halves its steps exactly and its points stay where they were.
fn curve_steps([p0, p1, p2, p3]: [P; 4]) -> u64 {
    let second =
        |p: P, q: P, r: P| crate::math::hypot(p.0 - 2.0 * q.0 + r.0, p.1 - 2.0 * q.1 + r.1);
    let most = second(p0, p1, p2).max(second(p1, p2, p3)) / FINE as f64;
    let steps = crate::math::ceil(crate::math::sqrt(3.0 * most / (4.0 * TOLERANCE)));
    if steps >= (1u64 << 62) as f64 {
        return 1 << 62;
    }
    (steps as u64).max(1).next_power_of_two()
}

/// A cubic's point at `t`.
fn point_at([p0, p1, p2, p3]: [P; 4], t: f64) -> P {
    let u = 1.0 - t;
    let (a, b, c, d) = (u * u * u, 3.0 * u * u * t, 3.0 * u * t * t, t * t * t);
    (
        a * p0.0 + b * p1.0 + c * p2.0 + d * p3.0,
        a * p0.1 + b * p1.1 + c * p2.1 + d * p3.1,
    )
}

/// The pattern's entry after `index`, of `count`.
fn next(index: usize, count: usize) -> usize {
    (index + 1).checked_rem(count).unwrap_or(0)
}

/// A sink whose every coverage is scaled: a dash pattern too fine to
/// draw is its solid stroke at the coverage its dashes average.
struct Scaled<'o, S> {
    out: &'o mut S,
    scale: f32,
}

impl<S: Spans> Spans for Scaled<'_, S> {
    fn span(&mut self, y: i32, x: i32, alpha: &[u8]) {
        let mut buffer = [0u8; 256];
        let mut x = x;
        for chunk in alpha.chunks(buffer.len()) {
            for (out, &a) in buffer.iter_mut().zip(chunk) {
                *out = crate::math::round32(f32::from(a) * self.scale) as u8;
            }
            self.out
                .span(y, x, buffer.get(..chunk.len()).unwrap_or_default());
            // A chunk is at most 256 long.
            x += chunk.len() as i32;
        }
    }

    fn solid(&mut self, y: i32, x: i32, len: u32, alpha: u8) {
        let alpha = crate::math::round32(f32::from(alpha) * self.scale) as u8;
        if alpha > 0 {
            self.out.solid(y, x, len, alpha);
        }
    }
}

impl Rasterizer {
    /// Strokes `path` with `stroke` into the cells of `region` under
    /// `map`, as `fill` fills: the outline is made in the path's units
    /// and each of its lines mapped and clipped as a fill's are, so the
    /// pen is an ellipse in device pixels under a map that stretches one
    /// way more; its winding is folded on cells `FINE` times finer each
    /// way. A stroke charges `work` and is bounded by the edge limit as
    /// a fill is, and refuses as it does.
    /// A width, limit, offset or dash that is not finite, a negative
    /// width or dash, or a limit below 1 refuses the stroke,
    /// `FillError::Size`, as does a point that is not finite.
    #[allow(clippy::too_many_arguments)]
    pub fn stroke(
        &mut self,
        admission: &dyn crate::allocation::Reservations,
        path: impl IntoIterator<Item = Segment>,
        map: &Affine,
        stroke: &Stroke<'_>,
        region: Region,
        work: &mut Work,
        out: &mut impl Spans,
    ) -> Result<(), FillError> {
        self.stroke_within(admission, path, map, stroke, region, None, work, out)
    }

    /// `stroke`, and with `clip` only within it, exactly, as
    /// `fill_within` clips a fill: the outline's lines are cut to it on
    /// the fine cells.
    #[allow(clippy::too_many_arguments)]
    pub fn stroke_within(
        &mut self,
        admission: &dyn crate::allocation::Reservations,
        path: impl IntoIterator<Item = Segment>,
        map: &Affine,
        stroke: &Stroke<'_>,
        region: Region,
        clip: Option<ClipRect>,
        work: &mut Work,
        out: &mut impl Spans,
    ) -> Result<(), FillError> {
        let valid = stroke.width.is_finite()
            && stroke.width >= 0.0
            && stroke.miter_limit.is_finite()
            && stroke.miter_limit >= 1.0
            && stroke.dash_offset.is_finite()
            && stroke
                .dashes
                .iter()
                .all(|&dash| dash.is_finite() && dash >= 0.0);
        if !valid {
            return Err(FillError::Size);
        }
        // At least the map's greatest stretch, at most √2 times it.
        let stretch = crate::math::hypot(
            crate::math::hypot(map.a, map.b),
            crate::math::hypot(map.c, map.d),
        );
        let half = stroke.width / 2.0;
        let mut dashes = Dashes::new(stroke.dashes, stroke.dash_offset);
        let mut scale = 1.0f32;
        // The map's greatest stretch itself, its larger singular value: a
        // period's length in pixels along the way it is longest.
        let greatest = (crate::math::hypot(map.a + map.d, map.c - map.b)
            + crate::math::hypot(map.a - map.d, map.b + map.c))
            / 2.0;
        if let Some(pattern) = &dashes {
            if pattern.sum * greatest < FINEST_PERIOD {
                scale = pattern.duty(stroke.cap, stroke.width) as f32;
                dashes = None;
            }
        }
        let fine = FINE as f64;
        let scaled = Affine {
            a: map.a * fine,
            b: map.b * fine,
            c: map.c * fine,
            d: map.d * fine,
            e: map.e * fine,
            f: map.f * fine,
        };
        // The rasterizer's held dots, lent to the walker and given back.
        let mut dots = core::mem::take(&mut self.dots);
        let held = &mut dots;
        let draw = |flat: &mut Flattener<'_>| {
            let pen = Pen {
                flat,
                map: &scaled,
                half,
                stretch: stretch * fine,
                cap: stroke.cap,
                limit: stroke.miter_limit,
                at: (0.0, 0.0),
                dir: None,
                start: (0.0, 0.0),
                first: None,
                run: 0.0,
                smooth: None,
                opening: None,
                apart: f64::NEG_INFINITY,
                closing: false,
            };
            let mut walker = Walker {
                pen,
                dashes,
                join: stroke.join,
                margin: (stretch * half * core::f64::consts::SQRT_2 + 1.0) * fine,
                index: 0,
                left: 0.0,
                on: true,
                first: First::Off,
                open: false,
                drew: false,
                start: (0.0, 0.0),
                at: (0.0, 0.0),
                dir: None,
                tangent: None,
                dots: core::mem::take(held),
            };
            let draws = half > 0.0 && stretch > 0.0;
            for segment in path {
                walker.pen.flat.charge(SEGMENT_WORK)?;
                let points: &[(f32, f32)] = match &segment {
                    Segment::Move(to) | Segment::Line(to) => core::slice::from_ref(to),
                    Segment::Quad(c, to) => &[*c, *to],
                    Segment::Cubic(c1, c2, to) => &[*c1, *c2, *to],
                    Segment::Close => &[],
                };
                if !points.iter().all(|p| p.0.is_finite() && p.1.is_finite()) {
                    return Err(FillError::Size);
                }
                if draws {
                    walker.segment(segment)?;
                }
            }
            if draws {
                walker.end(false)?;
                // A path of no length: its square dots along the x axis.
                walker.place_dots((1.0, 0.0))?;
            }
            *held = core::mem::take(&mut walker.dots);
            Ok(())
        };
        let covered = if scale < 1.0 {
            let mut scaled_out = Scaled { out, scale };
            self.cover(
                admission,
                &scaled,
                Cells::Fine,
                region,
                clip,
                work,
                &mut scaled_out,
                draw,
            )
        } else {
            self.cover(
                admission,
                &scaled,
                Cells::Fine,
                region,
                clip,
                work,
                out,
                draw,
            )
        };
        dots.clear();
        if dots.capacity() <= RETAINED_DOTS {
            self.dots = dots;
        }
        covered
    }
}

/// A dash pattern, doubled if odd, and where each subpath starts in it.
struct Dashes<'d> {
    pattern: &'d [f32],
    count: usize,
    sum: f64,
    index: usize,
    left: f64,
}

impl<'d> Dashes<'d> {
    /// The pattern, unless it is empty or sums to 0 and so is solid.
    /// SVG 2's dash positions: the offset modulo the sum, and the first
    /// entry whose running sum reaches it, so an offset on a dash's end
    /// starts with that dash at no length.
    fn new(pattern: &'d [f32], offset: f64) -> Option<Self> {
        let count = if pattern.len().is_multiple_of(2) {
            pattern.len()
        } else {
            pattern.len() * 2
        };
        let mut dashes = Self {
            pattern,
            count,
            sum: 0.0,
            index: 0,
            left: 0.0,
        };
        dashes.sum = (0..count).map(|index| dashes.entry(index)).sum();
        if !(dashes.sum > 0.0 && dashes.sum.is_finite()) {
            return None;
        }
        let offset = crate::math::rem_euclid(offset, dashes.sum);
        let mut reached = 0.0;
        for index in 0..count {
            reached += dashes.entry(index);
            if reached >= offset || index + 1 == count {
                dashes.index = index;
                dashes.left = (reached - offset).max(0.0);
                break;
            }
        }
        Some(dashes)
    }

    fn entry(&self, index: usize) -> f64 {
        let at = index.checked_rem(self.pattern.len()).unwrap_or(0);
        self.pattern.get(at).map_or(0.0, |&value| f64::from(value))
    }

    /// The share of a line its dashes cover, each lengthened by what its
    /// two caps add along it: a square cap's half width, a round cap's
    /// half disc spread over the width.
    fn duty(&self, cap: Cap, width: f64) -> f64 {
        let extra = match cap {
            Cap::Butt => 0.0,
            Cap::Square => width,
            Cap::Round => core::f64::consts::PI * width / 4.0,
        };
        let on: f64 = (0..self.count)
            .step_by(2)
            .map(|index| self.entry(index) + extra)
            .sum();
        (on / self.sum).min(1.0)
    }
}

/// How a turn is joined: at a vertex of the path, by the stroke's join
/// on its outer side; within a flattened curve, by the pen swept round
/// on both sides, as the curve's normal turns there.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Turn {
    Join(Join),
    Sweep,
}

/// The pen: the edges of an outline piece, a run of segments under one
/// pen from a start to an end, in the path's units. Each segment adds its
/// two sides; each turn its outer join, and a pivot through the vertex on
/// the inner side; each end its cap. Edge for edge this is a rectangle
/// per segment and a wedge per join and cap, all wound alike, with the
/// edges they share cancelled. Where the two rectangles' overlap at a
/// turn lies within both, the inner side runs through where they meet
/// instead, taking it out; a point then winds once per piece holding it
/// less once per overlap taken out, at least once (DESIGN, "Outline").
struct Pen<'p, 'f> {
    flat: &'p mut Flattener<'f>,
    map: &'p Affine,
    half: f64,
    /// The map's stretch, in fine cells.
    stretch: f64,
    cap: Cap,
    limit: f64,
    at: P,
    dir: Option<P>,
    start: P,
    first: Option<P>,
    /// How far the pen has come since its last turn.
    run: f64,
    /// A sweep to this tangent with nothing yet along it, put off until
    /// what follows shows whether it is part of a smooth turn.
    smooth: Option<P>,
    /// The piece's first turn, from the tangent it starts along to its
    /// first step, and the length ahead: put off to its end, where a
    /// closed one may turn from its last step to its first in one.
    opening: Option<(P, f64)>,
    /// The most by which the disc about a turn's vertex that holds the
    /// overlap taken out there stands clear of the piece's start:
    /// unbounded once a turn pivots, and no turn has been made while it
    /// is -∞.
    apart: f64,
    /// The turn being made closes the piece.
    closing: bool,
}

impl Pen<'_, '_> {
    /// Every edge costs `EDGE_WORK`, whether it reaches the region or not.
    fn edge(&mut self, a: P, b: P) -> Result<(), FillError> {
        self.flat.charge(EDGE_WORK)?;
        let (a, b) = (
            self.flat.place_f64(self.map, a),
            self.flat.place_f64(self.map, b),
        );
        self.flat.line(a, b)
    }

    /// The point a half width to the left of `p` across `u`, or with
    /// `sign` -1 to its right.
    fn side(&self, p: P, u: P, sign: f64) -> P {
        add(p, mul(left(u), sign * self.half))
    }

    fn begin(&mut self, p: P) {
        self.at = p;
        self.start = p;
        self.dir = None;
        self.first = None;
        self.run = 0.0;
        self.smooth = None;
        self.opening = None;
        self.apart = f64::NEG_INFINITY;
    }

    /// Turns to `u` at the pen's point, the segment after `ahead` long:
    /// the first direction of a piece is kept for its start, and each
    /// later one joined. A sweep to a tangent with nothing along it waits:
    /// at a curve's smooth end, where the next segment starts along it or
    /// near it, the last chord turns to the next one as a step within a
    /// curve does, so the inner sides may meet.
    fn turn(&mut self, u: P, turn: Turn, ahead: f64) -> Result<(), FillError> {
        let Some(from) = self.dir else {
            self.first = Some(u);
            self.dir = Some(u);
            return Ok(());
        };
        if let Some(t) = self.smooth.take() {
            let near = self.near(t, u);
            if turn == Turn::Sweep || near {
                if ahead <= 0.0 {
                    if near {
                        self.smooth = Some(t);
                        return Ok(());
                    }
                    if between(from, t, u) {
                        self.smooth = Some(u);
                        return Ok(());
                    }
                } else if between(from, t, u) || (near && between(from, u, t)) {
                    return self.corner_to(u, Turn::Sweep, ahead);
                }
            }
            self.corner_to(t, Turn::Sweep, 0.0)?;
        }
        let Some(from) = self.dir else {
            return Ok(());
        };
        if ahead <= 0.0 && (turn == Turn::Sweep || self.near(from, u)) {
            self.smooth = Some(u);
            return Ok(());
        }
        // Still where the piece started, along its first direction.
        let unturned = self.apart == f64::NEG_INFINITY && self.opening.is_none();
        if turn == Turn::Sweep && unturned && self.at == self.start && Some(from) == self.first {
            self.opening = Some((u, ahead));
            self.dir = Some(u);
            return Ok(());
        }
        self.corner_to(u, turn, ahead)
    }

    /// The piece closes at its start: its last turn joined to its first
    /// direction and, past a first turn put off, on to its first step.
    fn close(&mut self, join: Turn) -> Result<(), FillError> {
        let Some(first) = self.first else {
            return Ok(());
        };
        self.turn(first, join, 0.0)?;
        if let Some((step, ahead)) = self.opening.take() {
            self.closing = true;
            let turned = self.turn(step, Turn::Sweep, ahead);
            self.closing = false;
            turned?;
            return self.settle();
        }
        self.settle()?;
        self.rejoin(first)
    }

    /// Ends along `first`, as the piece's first rectangle starts: a join
    /// to it within the tolerance of none was let go for the sweep put
    /// off, which ends along the tangent before it.
    fn rejoin(&mut self, first: P) -> Result<(), FillError> {
        if self.dir != Some(first) {
            self.corner_to(first, Turn::Sweep, 0.0)?;
        }
        Ok(())
    }

    /// The first turn, if put off, made where the piece started.
    fn open(&mut self) -> Result<(), FillError> {
        match (self.opening.take(), self.first) {
            (Some((step, ahead)), Some(first)) => {
                self.corner(self.start, (first, 0.0), (step, ahead), Turn::Sweep)
            }
            _ => Ok(()),
        }
    }

    /// The sweep put off, if any, made.
    fn settle(&mut self) -> Result<(), FillError> {
        match self.smooth.take() {
            Some(t) => self.corner_to(t, Turn::Sweep, 0.0),
            None => Ok(()),
        }
    }

    fn corner_to(&mut self, u: P, turn: Turn, ahead: f64) -> Result<(), FillError> {
        if let Some(from) = self.dir {
            self.corner(self.at, (from, self.run), (u, ahead), turn)?;
        }
        self.run = 0.0;
        self.dir = Some(u);
        Ok(())
    }

    /// Whether a join from `t` to `u` strays from none by at most the
    /// tolerance: a miter's tip, or the arc a sweep would add, at most
    /// h (1 - cos θ) out.
    fn near(&self, t: P, u: P) -> bool {
        let cosine = dot(t, u);
        cosine > 0.0 && self.stretch * self.half * (1.0 - cosine) <= TOLERANCE * FINE as f64
    }

    /// Along the pen's direction to `q`.
    fn advance(&mut self, q: P) -> Result<(), FillError> {
        self.settle()?;
        let Some(u) = self.dir else {
            return Ok(());
        };
        if q == self.at {
            return Ok(());
        }
        self.edge(self.side(self.at, u, 1.0), self.side(q, u, 1.0))?;
        self.edge(self.side(q, u, -1.0), self.side(self.at, u, -1.0))?;
        self.run += norm(sub(q, self.at));
        self.at = q;
        Ok(())
    }

    /// The turn at `p` from `u1` to `u2`. Every arc here runs clockwise,
    /// as every rectangle is wound: on a right turn the outer side is the
    /// left one, on a left turn the right; a reversal turns about the
    /// left. A sweep adds the inner side's wedge too, so past a curve's
    /// centre of curvature the pen's sides still meet.
    fn corner(
        &mut self,
        p: P,
        (u1, behind): (P, f64),
        (u2, ahead): (P, f64),
        turn: Turn,
    ) -> Result<(), FillError> {
        if u1 == u2 {
            return Ok(());
        }
        let cosine = dot(u1, u2);
        let outer_left = cross(u1, u2) <= 0.0;
        let (a, b, va, vb) = if outer_left {
            (
                self.side(p, u1, 1.0),
                self.side(p, u2, 1.0),
                left(u1),
                left(u2),
            )
        } else {
            (
                self.side(p, u2, -1.0),
                self.side(p, u1, -1.0),
                right(u2),
                right(u1),
            )
        };
        match turn {
            Turn::Join(Join::Bevel) => self.edge(a, b)?,
            // SVG 2: a miter while 1 / sin(θ / 2) is at most the limit,
            // θ the angle between the segments, π less the turn.
            Turn::Join(Join::Miter) if self.limit * self.limit * (1.0 + cosine) >= 2.0 => {
                let tip = add(p, mul(add(va, vb), self.half / (1.0 + cosine)));
                self.edge(a, tip)?;
                self.edge(tip, b)?;
            }
            Turn::Join(Join::Miter) => self.edge(a, b)?,
            Turn::Join(Join::Round) | Turn::Sweep => self.arc(p, (a, va), (b, vb))?,
        }
        // The inner side. Its two sides meet h tan(θ/2) before and after
        // the vertex; where the rectangles' overlap there lies within both
        // segments, through that point, the overlap taken out. Otherwise,
        // a pivot through the vertex, and for a sweep the wedge between
        // the two inner sides, from the pivot round, unless a segment
        // holds it.
        let (c, d, inner) = if outer_left {
            (
                self.side(p, u2, -1.0),
                self.side(p, u1, -1.0),
                add(right(u1), right(u2)),
            )
        } else {
            (
                self.side(p, u1, 1.0),
                self.side(p, u2, 1.0),
                add(left(u1), left(u2)),
            )
        };
        let reach = if 1.0 + cosine > 0.0 {
            self.half * crate::math::sqrt((1.0 - cosine) / (1.0 + cosine))
        } else {
            f64::INFINITY
        };
        // The overlap taken out reaches h sin θ back along each segment
        // as well: it is within both only when that is too.
        let back = reach.max(self.half * cross(u1, u2).abs());
        // The disc about p that holds the overlap. A closed piece's last
        // turn meets only if some other overlap lies clear of it, so no
        // point is in every one.
        let disc = self.half * crate::math::sqrt(2.0 / (1.0 + cosine));
        let clear = !self.closing || self.apart > disc;
        if back <= behind && back <= ahead && clear {
            let from_start = norm(sub(p, self.start));
            self.apart = self.apart.max(from_start - disc);
            let meet = add(p, mul(inner, self.half / (1.0 + cosine)));
            self.edge(c, meet)?;
            return self.edge(meet, d);
        }
        self.apart = f64::INFINITY;
        self.edge(c, p)?;
        self.edge(p, d)?;
        // The wedge lies within the segment behind once that is h sin θ
        // long (h past a quarter turn), and within the one ahead
        // likewise: it is drawn only where neither holds it.
        let wedge = if cosine >= 0.0 {
            self.half * cross(u1, u2).abs()
        } else {
            self.half
        };
        let held = wedge <= behind.max(ahead);
        if turn == Turn::Sweep && !held {
            // From the pivot out along one inner side, round clockwise
            // to the other, and back.
            let (vd, vc) = if outer_left {
                (right(u1), right(u2))
            } else {
                (left(u2), left(u1))
            };
            self.edge(p, d)?;
            self.arc(p, (d, vd), (c, vc))?;
            self.edge(c, p)?;
        }
        Ok(())
    }

    /// The cap at `p` across `u`: at a piece's end, from its left side
    /// round its front to its right; at its start, from its right side
    /// round its back to its left.
    fn cap(&mut self, p: P, u: P, start: bool) -> Result<(), FillError> {
        let (a, b, va, ahead) = if start {
            (
                self.side(p, u, -1.0),
                self.side(p, u, 1.0),
                right(u),
                mul(u, -1.0),
            )
        } else {
            (self.side(p, u, 1.0), self.side(p, u, -1.0), left(u), u)
        };
        match self.cap {
            Cap::Butt => self.edge(a, b),
            Cap::Square => {
                let out = mul(ahead, self.half);
                self.edge(a, add(a, out))?;
                self.edge(add(a, out), add(b, out))?;
                self.edge(add(b, out), b)
            }
            Cap::Round => self.arc(p, (a, va), (b, mul(va, -1.0))),
        }
    }

    fn cap_end(&mut self) -> Result<(), FillError> {
        self.settle()?;
        self.open()?;
        match self.dir {
            Some(u) => self.cap(self.at, u, false),
            None => Ok(()),
        }
    }

    fn cap_start(&mut self) -> Result<(), FillError> {
        match self.first {
            Some(u) => self.cap(self.start, u, true),
            None => Ok(()),
        }
    }

    /// A clockwise arc of the pen's circle about `center`, from `a` (at
    /// unit `va` from it) to `b` (at `vb`), at most half a turn. Past a
    /// quarter turn it is split a quarter turn in.
    fn arc(&mut self, center: P, (a, va): (P, P), (b, vb): (P, P)) -> Result<(), FillError> {
        if dot(va, vb) < 0.0 {
            let vm = right(va);
            let m = add(center, mul(vm, self.half));
            self.arc_piece(center, (a, va), (m, vm), 0)?;
            self.arc_piece(center, (m, vm), (b, vb), 0)
        } else {
            self.arc_piece(center, (a, va), (b, vb), 0)
        }
    }

    /// At most a quarter turn: its chord once that strays within the
    /// tolerance, or once the triangle of its ends and their tangents'
    /// meeting, which holds it, misses the region (the arc and chord then
    /// close a loop outside it); halved otherwise.
    fn arc_piece(
        &mut self,
        center: P,
        (a, va): (P, P),
        (b, vb): (P, P),
        depth: u32,
    ) -> Result<(), FillError> {
        self.flat.charge(ARC_WORK)?;
        let cosine = dot(va, vb).clamp(0.0, 1.0);
        let chord = sub(va, vb);
        // r (1 - cos(θ/2)), as r sin²(θ/2) / (1 + cos(θ/2)), without the
        // cancellation at small θ; in fine cells, against the tolerance
        // in them.
        let half_cosine = crate::math::sqrt((1.0 + cosine) / 2.0);
        let stray = self.stretch * self.half * dot(chord, chord) / (4.0 * (1.0 + half_cosine));
        if stray <= TOLERANCE * FINE as f64 || depth >= MAX_ARC_DEPTH {
            return self.edge(a, b);
        }
        let tip = add(center, mul(add(va, vb), self.half / (1.0 + cosine)));
        let (size, _) = self.flat.size();
        let hull = [
            self.flat.place_f64(self.map, a),
            self.flat.place_f64(self.map, b),
            self.flat.place_f64(self.map, tip),
        ];
        let Some(vm) = unit(add(va, vb)) else {
            return self.edge(a, b);
        };
        if misses(&hull, size, 0.0) {
            return self.edge(a, b);
        }
        let m = add(center, mul(vm, self.half));
        self.arc_piece(center, (a, va), (m, vm), depth + 1)?;
        self.arc_piece(center, (m, vm), (b, vb), depth + 1)
    }
}

/// Where the first dash of a subpath stands.
#[derive(Clone, Copy)]
enum First {
    /// The subpath starts in a gap.
    Off,
    /// It is the pen's piece still.
    Open,
    /// It ended, its start (point and direction) not yet capped: a
    /// closed subpath whose last dash reaches its start joins the two
    /// instead.
    Deferred(P, P),
}

/// The path walked into pen pieces: subpaths, segments flattened, and
/// dashes cut along them.
struct Walker<'p, 'f, 'd> {
    pen: Pen<'p, 'f>,
    dashes: Option<Dashes<'d>>,
    join: Join,
    /// Fine cells within which anything the walker puts in place of
    /// what lies outside the region stays outside it: √2 half widths
    /// under the map's stretch, a square cap's corner, and a pixel.
    margin: f64,
    index: usize,
    left: f64,
    on: bool,
    first: First,
    open: bool,
    drew: bool,
    start: P,
    at: P,
    dir: Option<P>,
    /// The latest segment's direction, for a square dot (SVG 2 paths
    /// §9.4: a zero-length segment takes the direction before it).
    tangent: Option<P>,
    /// Square dots before any segment with a direction, which take the
    /// first such segment's (§9.4: or the one after it; the x axis for a
    /// path of no length).
    dots: Vec<P>,
}

impl Walker<'_, '_, '_> {
    fn segment(&mut self, segment: Segment) -> Result<(), FillError> {
        let wide = |(x, y): (f32, f32)| (f64::from(x), f64::from(y));
        let join = Turn::Join(self.join);
        match segment {
            Segment::Move(to) => {
                self.end(false)?;
                self.begin(wide(to));
            }
            Segment::Line(to) => {
                self.reopen();
                self.line_to(wide(to), join)?;
            }
            Segment::Quad(control, to) => {
                self.reopen();
                let (control, to) = (wide(control), wide(to));
                let from = self.at;
                let lift = |end: P| add(end, mul(sub(control, end), 2.0 / 3.0));
                self.curve_to([from, lift(from), lift(to), to])?;
            }
            Segment::Cubic(first, second, to) => {
                self.reopen();
                let from = self.at;
                self.curve_to([from, wide(first), wide(second), wide(to)])?;
            }
            Segment::Close => {
                if self.open {
                    self.drew = true;
                    // It ends at the start, where what follows a close
                    // starts (SVG).
                    self.line_to(self.start, join)?;
                    self.end(true)?;
                }
            }
        }
        Ok(())
    }

    /// A drawing command with no subpath open (one after a close) opens
    /// one where the pen is.
    fn reopen(&mut self) {
        if !self.open {
            self.begin(self.at);
        }
        self.drew = true;
    }

    fn begin(&mut self, p: P) {
        self.open = true;
        self.drew = false;
        self.start = p;
        self.at = p;
        self.dir = None;
        match &self.dashes {
            Some(dashes) => {
                self.index = dashes.index;
                self.left = dashes.left;
                self.on = dashes.index.is_multiple_of(2);
                self.first = if self.on { First::Open } else { First::Off };
            }
            None => {
                self.on = true;
                self.first = First::Open;
            }
        }
        if self.on {
            self.pen.begin(p);
        }
    }

    /// Turns to `u`, the segment after `ahead` long.
    fn turn(&mut self, u: P, turn: Turn, ahead: f64) -> Result<(), FillError> {
        self.pen.flat.charge(TURN_WORK)?;
        if self.tangent.is_none() {
            self.place_dots(u)?;
        }
        self.dir = Some(u);
        self.tangent = Some(u);
        if self.on {
            // Within a dash, as far as it goes.
            let ahead = if self.dashes.is_some() {
                ahead.min(self.left)
            } else {
                ahead
            };
            self.pen.turn(u, turn, ahead)?;
        }
        Ok(())
    }

    fn line_to(&mut self, q: P, turn: Turn) -> Result<(), FillError> {
        let from = self.at;
        let length = norm(sub(q, from));
        if !(length > 0.0 && length.is_finite()) {
            return Ok(());
        }
        let u = mul(sub(q, from), 1.0 / length);
        self.turn(u, turn, length)?;
        if self.dashes.is_none() {
            return self.advance(q, u, length);
        }
        // Dashes are cut only along the part whose stroke may reach the
        // region; the pattern moves past the rest in a step.
        self.pen.flat.charge(1)?;
        let (size, _) = self.pen.flat.size();
        let ends = (
            self.pen.flat.place_f64(self.pen.map, from),
            self.pen.flat.place_f64(self.pen.map, q),
        );
        let Some((enter, leave)) = clip(ends, size, self.margin) else {
            return self.skip(q, u, length);
        };
        let along = |t: f64| add(from, mul(sub(q, from), t));
        let (near, far) = (length * enter, length * leave);
        if enter > 0.0 {
            self.skip(along(enter), u, near)?;
        }
        if leave < 1.0 {
            self.advance(along(leave), u, far - near)?;
            return self.skip(q, u, length - far);
        }
        self.advance(q, u, length - near)
    }

    /// Along `u` to `q`, `length` away, cutting dashes as they fall: a
    /// dash ending at `q` ends there, not past the turn after it, and one
    /// starting there takes the next segment's direction.
    fn advance(&mut self, q: P, u: P, length: f64) -> Result<(), FillError> {
        let from = self.at;
        self.at = q;
        let Some(dashes) = &self.dashes else {
            return self.pen.advance(q);
        };
        let (count, mut s) = (dashes.count, 0.0);
        loop {
            self.pen.flat.charge(1)?;
            if self.left > length - s {
                self.left -= length - s;
                if self.on {
                    self.pen.advance(q)?;
                }
                return Ok(());
            }
            s += self.left;
            let ends = s >= length;
            let x = if ends { q } else { add(from, mul(u, s)) };
            if self.on {
                self.pen.advance(x)?;
                self.end_dash(u)?;
            }
            self.index = next(self.index, count);
            self.left = self.entry();
            self.on = self.index.is_multiple_of(2);
            if self.on {
                self.pen.begin(x);
                if !ends {
                    self.pen.turn(u, Turn::Sweep, 0.0)?;
                }
            }
        }
    }

    /// `advance` for a line whose whole stroke misses the region: the
    /// pattern moves on by `length`, and the line is drawn solid, its
    /// dashes' ends moved to `q`, all outside the region.
    fn skip(&mut self, q: P, u: P, length: f64) -> Result<(), FillError> {
        let Some(dashes) = &self.dashes else {
            self.at = q;
            return self.pen.advance(q);
        };
        let (count, sum) = (dashes.count, dashes.sum);
        let was = self.on;
        self.pen.flat.charge(1)?;
        if self.left > length {
            self.left -= length;
        } else {
            self.pen.flat.charge(WRAP_WORK)?;
            let mut rest = (length - self.left) % sum;
            self.index = next(self.index, count);
            self.left = self.entry();
            while self.left <= rest && rest > 0.0 {
                self.pen.flat.charge(1)?;
                rest -= self.left;
                self.index = next(self.index, count);
                self.left = self.entry();
            }
            self.left -= rest;
        }
        self.on = self.index.is_multiple_of(2);
        self.at = q;
        match (was, self.on) {
            (true, true) => self.pen.advance(q),
            (true, false) => {
                self.pen.advance(q)?;
                self.end_dash(u)
            }
            (false, true) => {
                self.pen.begin(q);
                self.pen.turn(u, Turn::Sweep, 0.0)
            }
            (false, false) => Ok(()),
        }
    }

    fn entry(&self) -> f64 {
        self.dashes
            .as_ref()
            .map_or(0.0, |dashes| dashes.entry(self.index))
    }

    /// A dash ends: capped at both ends, but for a subpath's first dash,
    /// whose start waits for the subpath's end. One of no length, begun
    /// at a segment's end, is capped along `u`.
    fn end_dash(&mut self, u: P) -> Result<(), FillError> {
        if self.pen.dir.is_none() {
            self.pen.turn(u, Turn::Sweep, 0.0)?;
        }
        if let (First::Open, Some(first)) = (self.first, self.pen.first) {
            self.first = First::Deferred(self.pen.start, first);
            return self.pen.cap_end();
        }
        self.pen.cap_end()?;
        self.pen.cap_start()
    }

    /// A segment's cubic, turned to and from along its true end tangents,
    /// its steps those of its whole.
    fn curve_to(&mut self, points: [P; 4]) -> Result<(), FillError> {
        self.pen.flat.charge(CURVE_WORK)?;
        let Some((t0, t3)) = tangents(points) else {
            return Ok(());
        };
        let device = points.map(|point| self.pen.flat.place_f64(self.pen.map, point));
        let steps = curve_steps(device);
        self.turn(t0, Turn::Join(self.join), 0.0)?;
        self.curve(points, device, 0, steps)?;
        self.turn(t3, Turn::Sweep, 0.0)
    }

    /// A cubic in the path's units, flattened in `steps` equal steps,
    /// each a segment turned to by a sweep, so the stroke is the pen
    /// swept along the flattened curve. One whose stroke misses the
    /// region is its chord, all outside it. One with more steps than a
    /// piece may have, or far larger than the region, is halved, each
    /// half taking half the steps: its points and turns are its whole's,
    /// whatever the region.
    fn curve(
        &mut self,
        points: [P; 4],
        device: [P; 4],
        splits: u32,
        steps: u64,
    ) -> Result<(), FillError> {
        self.pen.flat.charge(PIECE_WORK)?;
        let [p0, p1, p2, p3] = points;
        let ((width, height), diagonal) = self.pen.flat.size();
        if misses(&device, (width, height), self.margin) {
            let length = if self.dashes.is_some() {
                self.flattened_length(points, steps.min(MAX_PIECE_STEPS))?
            } else {
                0.0
            };
            let Some(chord) = unit(sub(p3, p0)).or(self.dir) else {
                return Ok(());
            };
            self.turn(chord, Turn::Sweep, 0.0)?;
            return self.skip(p3, chord, length);
        }
        let spread = |values: [f64; 4]| {
            values.iter().copied().fold(f64::NEG_INFINITY, f64::max)
                - values.iter().copied().fold(f64::INFINITY, f64::min)
        };
        let extent = spread(device.map(|p| p.0)).max(spread(device.map(|p| p.1)));
        let large = steps > MAX_PIECE_STEPS || extent > 4.0 * diagonal;
        if large && steps >= 2 && splits < MAX_SPLITS {
            let mid = |p: P, q: P| mul(add(p, q), 0.5);
            let (a, b, c) = (mid(p0, p1), mid(p1, p2), mid(p2, p3));
            let (d, e) = (mid(a, b), mid(b, c));
            let f = mid(d, e);
            let [q0, q1, q2, q3] = device;
            let (da, db, dc) = (mid(q0, q1), mid(q1, q2), mid(q2, q3));
            let (dd, de) = (mid(da, db), mid(db, dc));
            let df = mid(dd, de);
            self.curve([p0, a, d, f], [q0, da, dd, df], splits + 1, steps / 2)?;
            return self.curve([f, e, c, p3], [df, de, dc, q3], splits + 1, steps / 2);
        }
        let steps = steps.min(MAX_PIECE_STEPS);
        for step in 1..=steps {
            self.pen.flat.charge(1)?;
            let next = if step == steps {
                p3
            } else {
                point_at(points, step as f64 / steps as f64)
            };
            self.line_to(next, Turn::Sweep)?;
        }
        Ok(())
    }

    /// The length of a cubic as flattened, for the dash pattern past one
    /// that misses the region: its steps' chords by forward differences,
    /// within rounding of the points the steps would take.
    fn flattened_length(&mut self, points: [P; 4], steps: u64) -> Result<f64, FillError> {
        self.pen.flat.charge(steps)?;
        let [p0, p1, p2, p3] = points;
        let h = 1.0 / steps as f64;
        let (h2, h3) = (h * h, h * h * h);
        // B(t) = a t³ + b t² + c t + p0.
        let a = add(sub(p3, p0), mul(sub(p1, p2), 3.0));
        let b = mul(add(sub(p0, mul(p1, 2.0)), p2), 3.0);
        let c = mul(sub(p1, p0), 3.0);
        let mut chord = add(add(mul(a, h3), mul(b, h2)), mul(c, h));
        let mut second = add(mul(a, 6.0 * h3), mul(b, 2.0 * h2));
        let third = mul(a, 6.0 * h3);
        let mut length = 0.0;
        for _ in 0..steps {
            length += norm(chord);
            chord = add(chord, second);
            second = add(second, third);
        }
        Ok(length)
    }

    /// The square dots waiting for a direction, placed along `u`.
    fn place_dots(&mut self, u: P) -> Result<(), FillError> {
        for &p in &self.dots {
            self.pen.cap(p, u, false)?;
            self.pen.cap(p, u, true)?;
        }
        self.dots.clear();
        Ok(())
    }

    /// The subpath ends: an open one's pieces capped, a closed one's
    /// last joined to its first, and a zero-length one with round or
    /// square caps a dot (SVG 2 §13.5.4), when its start is in a dash.
    fn end(&mut self, closed: bool) -> Result<(), FillError> {
        if !self.open {
            return Ok(());
        }
        self.open = false;
        let join = Turn::Join(self.join);
        let Some(_) = self.dir else {
            let starts_on = self
                .dashes
                .as_ref()
                .is_none_or(|dashes| dashes.index.is_multiple_of(2));
            if self.drew && starts_on && self.pen.cap != Cap::Butt {
                // A round dot is the same along any direction.
                let round = (self.pen.cap == Cap::Round).then_some((1.0, 0.0));
                match self.tangent.or(round) {
                    Some(u) => {
                        self.pen.cap(self.start, u, false)?;
                        self.pen.cap(self.start, u, true)?;
                    }
                    None => {
                        self.pen.flat.charge(1)?;
                        // Square dots held for a direction at most, 16
                        // bytes each: placed in the region, each a square
                        // of six edges, as many would pass the edge limit.
                        if self.dots.len() >= self.pen.flat.edge_limit() / 4 {
                            return Err(FillError::Edges);
                        }
                        crate::allocation::push_in(
                            self.pen.flat.admission,
                            &mut self.dots,
                            self.start,
                        )?;
                    }
                }
            }
            return Ok(());
        };
        match (closed, self.on, self.first) {
            (true, true, First::Open) => self.pen.close(join),
            (true, true, First::Deferred(_, first)) => {
                self.pen.turn(first, join, 0.0)?;
                self.pen.settle()?;
                self.pen.rejoin(first)?;
                self.pen.open()?;
                self.pen.cap_start()
            }
            (_, on, first) => {
                if on {
                    // A dash begun at the subpath's end is a dot along it,
                    // of no area butt.
                    if let (None, Some(u), false) =
                        (self.pen.dir, self.dir, self.pen.cap == Cap::Butt)
                    {
                        self.pen.turn(u, Turn::Sweep, 0.0)?;
                    }
                    self.pen.cap_end()?;
                    self.pen.cap_start()?;
                }
                if let First::Deferred(start, direction) = first {
                    self.pen.cap(start, direction, true)?;
                }
                Ok(())
            }
        }
    }
}
