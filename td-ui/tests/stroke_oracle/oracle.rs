//! An independent point-sampling oracle for `Rasterizer::stroke`, from
//! the review of td-ui's stroker. It shares no code with stroke.rs: a
//! stroke is the union of convex pieces in the path's own units (a
//! rectangle a segment, a wedge a join, a sector pair a curve step, a
//! cap an end), dashes are cut by SVG 2's "dash positions" (painting
//! §13.5.7) step for step, and a device sample is inside the stroke
//! when its point under the map's inverse is in some piece. A second,
//! slower oracle for curves sweeps the pen's normal along the true
//! cubic.
//!
//! Only std and td-ui's public types; `tests/stroke_oracle.rs` mounts
//! it beside the batteries that use it.
//!
//! What it does not model, so batteries stay off it:
//! - dashes on curves: the phase runs along the stroker's own
//!   flattening, a tenth of a pixel off this one's;
//! - a dash beginning exactly at an open subpath's end, which td draws
//!   as a dot (DESIGN, "Dashes") and the spec's positions do not make;
//! - a zero-length dash falling exactly on an interior vertex under
//!   square caps (td takes the direction before it, this the one after);
//! - patterns under a quarter pixel, which td draws at their average.
#![allow(dead_code)]

use td_ui::coverage::{
    Affine, FillError, Rasterizer, Region, Segment, Spans, Work, DEFAULT_FILL_WORK,
};
use td_ui::stroke::{Cap, Join, Stroke};

pub type P = (f64, f64);

pub fn add(p: P, q: P) -> P {
    (p.0 + q.0, p.1 + q.1)
}

pub fn sub(p: P, q: P) -> P {
    (p.0 - q.0, p.1 - q.1)
}

pub fn mul(p: P, k: f64) -> P {
    (p.0 * k, p.1 * k)
}

pub fn dot(p: P, q: P) -> f64 {
    p.0 * q.0 + p.1 * q.1
}

pub fn cross(p: P, q: P) -> f64 {
    p.0 * q.1 - p.1 * q.0
}

pub fn norm(p: P) -> f64 {
    p.0.hypot(p.1)
}

pub fn unit(p: P) -> Option<P> {
    let n = norm(p);
    (n > 0.0 && n.is_finite()).then(|| (p.0 / n, p.1 / n))
}

/// Seeded cases: xorshift64, the same on every host.
pub struct Rng(pub u64);

impl Rng {
    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    /// In [0, 1).
    pub fn f(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }

    pub fn range(&mut self, a: f64, b: f64) -> f64 {
        a + (b - a) * self.f()
    }

    pub fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    pub fn pick<T: Copy>(&mut self, of: &[T]) -> T {
        of[self.below(of.len())]
    }
}

// ------------------------------------------------------------ the sink

/// A cover's reports gathered into the region's cells, each checked to
/// be inside it, after the report before it and over no cell twice (as
/// td-ui/tests/stroke.rs has it).
pub struct Canvas {
    pub region: Region,
    pub alpha: Vec<u8>,
    reported: Vec<bool>,
    after: (i32, i32),
}

impl Canvas {
    pub fn new(region: Region) -> Self {
        let cells = ((region.right - region.left) * (region.bottom - region.top)) as usize;
        Self {
            region,
            alpha: vec![0; cells],
            reported: vec![false; cells],
            after: (i32::MIN, i32::MIN),
        }
    }

    pub fn width(&self) -> i32 {
        self.region.right - self.region.left
    }

    pub fn height(&self) -> i32 {
        self.region.bottom - self.region.top
    }

    /// The cell at column `x` and row `y` of the region, from its corner.
    pub fn get(&self, x: i32, y: i32) -> u8 {
        self.alpha[(y * self.width() + x) as usize]
    }

    /// The cell at device (x, y).
    pub fn at(&self, x: i32, y: i32) -> u8 {
        self.get(x - self.region.left, y - self.region.top)
    }

    pub fn area(&self) -> f64 {
        self.alpha.iter().map(|&a| f64::from(a) / 255.0).sum()
    }

    fn put(&mut self, y: i32, x: i32, alpha: impl ExactSizeIterator<Item = u8>) {
        let len = alpha.len() as i32;
        let r = self.region;
        assert!(y >= r.top && y < r.bottom && x >= r.left && x + len <= r.right);
        assert!((y, x) >= self.after, "report at {x},{y} out of order");
        self.after = (y, x + len);
        for (i, a) in alpha.enumerate() {
            let at = ((y - r.top) * self.width() + x - r.left) as usize + i;
            assert!(!self.reported[at], "cell reported twice");
            self.reported[at] = true;
            self.alpha[at] = a;
        }
    }
}

impl Spans for Canvas {
    fn span(&mut self, y: i32, x: i32, alpha: &[u8]) {
        self.put(y, x, alpha.iter().copied());
    }

    fn solid(&mut self, y: i32, x: i32, len: u32, alpha: u8) {
        self.put(y, x, std::iter::repeat_n(alpha, len as usize));
    }
}

pub struct Nothing;

impl Spans for Nothing {
    fn span(&mut self, _: i32, _: i32, _: &[u8]) {}
    fn solid(&mut self, _: i32, _: i32, _: u32, _: u8) {}
}

pub fn region(left: i32, top: i32, right: i32, bottom: i32) -> Region {
    Region {
        left,
        top,
        right,
        bottom,
    }
}

pub fn pen(width: f64, join: Join, cap: Cap) -> Stroke<'static> {
    Stroke {
        width,
        join,
        cap,
        miter_limit: 4.0,
        dashes: &[],
        dash_offset: 0.0,
    }
}

/// The stroke as td draws it, its result, and the work it spent.
pub fn stroke_by(
    path: &[Segment],
    map: &Affine,
    stroke: &Stroke<'_>,
    area: Region,
) -> (Canvas, Result<(), FillError>, u64) {
    let mut canvas = Canvas::new(area);
    let mut work = Work::new(DEFAULT_FILL_WORK);
    let stroked = Rasterizer::new().stroke(
        &UNLIMITED,
        path.iter().copied(),
        map,
        stroke,
        area,
        &mut work,
        &mut canvas,
    );
    (canvas, stroked, DEFAULT_FILL_WORK - work.left())
}

// --------------------------------------------------------- the pieces

/// Steps this oracle flattens a cubic into when none is given: its own
/// flattening, finer than the stroker's and not on its points.
pub const CURVE_STEPS: usize = 256;

/// How a direction is turned to: at a vertex of the path by the
/// stroke's join; within a flattened curve by the pen swept round on
/// both sides.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Join,
    Sweep,
}

#[derive(Clone, Copy, Debug)]
enum Ev {
    Turn(P, Kind),
    Adv(P),
}

#[derive(Clone, Debug)]
struct Sub {
    start: P,
    evs: Vec<Ev>,
    closed: bool,
    /// Whether a drawing command followed the moveto.
    drew: bool,
}

/// A dash, or an undashed subpath: capped at both ends unless `looped`.
#[derive(Clone, Debug)]
struct Piece {
    start: P,
    evs: Vec<Ev>,
    looped: bool,
}

fn wide(p: (f32, f32)) -> P {
    (f64::from(p.0), f64::from(p.1))
}

pub fn cubic_at([p0, p1, p2, p3]: [P; 4], t: f64) -> P {
    let u = 1.0 - t;
    let (a, b, c, d) = (u * u * u, 3.0 * u * u * t, 3.0 * u * t * t, t * t * t);
    (
        a * p0.0 + b * p1.0 + c * p2.0 + d * p3.0,
        a * p0.1 + b * p1.1 + c * p2.1 + d * p3.1,
    )
}

fn cubic_tangent([p0, p1, p2, p3]: [P; 4], t: f64) -> P {
    let u = 1.0 - t;
    let (a, b, c) = (3.0 * u * u, 6.0 * u * t, 3.0 * t * t);
    (
        a * (p1.0 - p0.0) + b * (p2.0 - p1.0) + c * (p3.0 - p2.0),
        a * (p1.1 - p0.1) + b * (p2.1 - p1.1) + c * (p3.1 - p2.1),
    )
}

fn line_event(s: &mut Sub, at: &mut P, q: P) {
    if let Some(u) = unit(sub(q, *at)) {
        s.evs.push(Ev::Turn(u, Kind::Join));
        s.evs.push(Ev::Adv(q));
        *at = q;
    }
}

fn cubic_events(s: &mut Sub, at: &mut P, points: [P; 4], steps: usize) {
    let [p0, p1, p2, p3] = points;
    let t0 = [sub(p1, p0), sub(p2, p0), sub(p3, p0)]
        .into_iter()
        .find_map(unit);
    let t3 = [sub(p3, p2), sub(p3, p1), sub(p3, p0)]
        .into_iter()
        .find_map(unit);
    let (Some(t0), Some(t3)) = (t0, t3) else {
        return;
    };
    s.evs.push(Ev::Turn(t0, Kind::Join));
    for i in 1..=steps {
        let to = if i == steps {
            p3
        } else {
            cubic_at(points, i as f64 / steps as f64)
        };
        if let Some(u) = unit(sub(to, *at)) {
            s.evs.push(Ev::Turn(u, Kind::Sweep));
            s.evs.push(Ev::Adv(to));
            *at = to;
        }
    }
    s.evs.push(Ev::Turn(t3, Kind::Sweep));
}

fn subpaths(path: &[Segment], steps: usize) -> Vec<Sub> {
    let fresh = |at: P| Sub {
        start: at,
        evs: vec![],
        closed: false,
        drew: false,
    };
    let mut subs = vec![];
    let mut cur: Option<Sub> = None;
    let mut at = (0.0, 0.0);
    for segment in path {
        match *segment {
            Segment::Move(p) => {
                subs.extend(cur.take());
                at = wide(p);
                cur = Some(fresh(at));
            }
            Segment::Line(q) => {
                let s = cur.get_or_insert_with(|| fresh(at));
                s.drew = true;
                line_event(s, &mut at, wide(q));
            }
            Segment::Quad(c, q) => {
                let s = cur.get_or_insert_with(|| fresh(at));
                s.drew = true;
                let (c, q, from) = (wide(c), wide(q), at);
                let lift = |end: P| add(end, mul(sub(c, end), 2.0 / 3.0));
                cubic_events(s, &mut at, [from, lift(from), lift(q), q], steps);
            }
            Segment::Cubic(a, b, q) => {
                let s = cur.get_or_insert_with(|| fresh(at));
                s.drew = true;
                let from = at;
                cubic_events(s, &mut at, [from, wide(a), wide(b), wide(q)], steps);
            }
            Segment::Close => {
                // What follows a close starts a subpath at its start.
                if let Some(mut s) = cur.take() {
                    s.drew = true;
                    let start = s.start;
                    line_event(&mut s, &mut at, start);
                    s.closed = true;
                    at = start;
                    subs.push(s);
                }
            }
        }
    }
    subs.extend(cur.take());
    subs
}

fn path_length(s: &Sub) -> f64 {
    let (mut at, mut length) = (s.start, 0.0);
    for ev in &s.evs {
        if let Ev::Adv(q) = ev {
            length += norm(sub(*q, at));
            at = *q;
        }
    }
    length
}

/// SVG 2 painting §13.5.7, "dash positions", step for step: where each
/// dash starts and ends along a subpath of `pathlength`.
pub fn dash_positions(pathlength: f64, dasharray: &[f32], offset: f64) -> Vec<(f64, f64)> {
    // 2. dashes, repeated if necessary so that it has an even number of
    // elements; 3. count; 4. sum.
    let mut dashes: Vec<f64> = dasharray.iter().map(|&d| f64::from(d)).collect();
    if dashes.len() % 2 == 1 {
        let again = dashes.clone();
        dashes.extend(again);
    }
    let count = dashes.len();
    let sum: f64 = dashes.iter().sum();
    // 5. no dashing: one dash, the whole subpath.
    if count == 0 || sum == 0.0 {
        return vec![(0.0, pathlength)];
    }
    let mut positions = vec![];
    // 7, 8. the offset, a negative one as sum - abs(offset), modulo sum.
    let mut offset = offset;
    if offset < 0.0 {
        offset = sum - (offset.abs() % sum);
    }
    offset %= sum;
    // 9. index, the smallest whose running sum is >= offset.
    let (mut index, mut reached) = (0, 0.0);
    for (i, dash) in dashes.iter().enumerate() {
        reached += dash;
        index = i;
        if reached >= offset {
            break;
        }
    }
    // 10, 11. the first dash, when index is even.
    let dashlength = (reached - offset).min(pathlength);
    if index % 2 == 0 {
        positions.push((0.0, dashlength));
    }
    // 12, 13. the rest.
    let mut position = dashlength;
    while position < pathlength {
        index = (index + 1) % count;
        let dashlength = dashes[index].min(pathlength - position);
        if index % 2 == 0 {
            positions.push((position, position + dashlength));
        }
        position += dashlength;
        assert!(positions.len() < 1_000_000, "the oracle is not for this");
    }
    positions
}

/// The part of a subpath from `from` to `to` along it. A dash ending
/// exactly on a vertex ends there, without the join; one starting there
/// starts along the segment after it.
fn extract(s: &Sub, from: f64, to: f64, total: f64) -> Option<Piece> {
    let advances = s.evs.iter().filter(|e| matches!(e, Ev::Adv(_))).count();
    let (mut d, mut at, mut seen) = (0.0, s.start, 0);
    let mut dir: Option<P> = None;
    let mut piece: Option<Piece> = None;
    for ev in &s.evs {
        match *ev {
            Ev::Turn(u, kind) => {
                if let Some(p) = piece.as_mut() {
                    p.evs.push(Ev::Turn(u, kind));
                }
                dir = Some(u);
            }
            Ev::Adv(q) => {
                seen += 1;
                let last = seen == advances;
                // The last segment ends at the length the positions used.
                let d1 = if last { total } else { d + norm(sub(q, at)) };
                let u = dir?;
                if piece.is_none() && from >= d && (from < d1 || (last && from <= d1)) {
                    let start = if from == d {
                        at
                    } else if from >= d1 {
                        q
                    } else {
                        add(at, mul(u, from - d))
                    };
                    piece = Some(Piece {
                        start,
                        evs: vec![Ev::Turn(u, Kind::Sweep)],
                        looped: false,
                    });
                }
                if let Some(p) = piece.as_mut() {
                    if to <= d1 {
                        let end = if to >= d1 { q } else { add(at, mul(u, to - d)) };
                        p.evs.push(Ev::Adv(end));
                        return piece;
                    }
                    p.evs.push(Ev::Adv(q));
                }
                d = d1;
                at = q;
            }
        }
    }
    piece
}

/// A convex piece of a stroke, in the path's units.
#[derive(Clone, Debug)]
pub enum Shape {
    /// From `a` along unit `u` for `len`, `h` either side.
    Rect {
        a: P,
        u: P,
        len: f64,
        h: f64,
    },
    Tri(P, P, P),
    /// Convex, its points in order.
    Quad(P, P, P, P),
    /// Of the disc of radius `h` about `c`, between unit `n1` and `n2`,
    /// under half a turn apart.
    Sector {
        c: P,
        n1: P,
        n2: P,
        h: f64,
    },
    /// The half of that disc ahead of `c` along `ahead`.
    Half {
        c: P,
        ahead: P,
        h: f64,
    },
}

fn in_triangle(p: P, a: P, b: P, c: P) -> bool {
    let d1 = cross(sub(b, a), sub(p, a));
    let d2 = cross(sub(c, b), sub(p, b));
    let d3 = cross(sub(a, c), sub(p, c));
    let negative = d1 < 0.0 || d2 < 0.0 || d3 < 0.0;
    let positive = d1 > 0.0 || d2 > 0.0 || d3 > 0.0;
    !(negative && positive)
}

impl Shape {
    pub fn contains(&self, p: P) -> bool {
        match self {
            Shape::Rect { a, u, len, h } => {
                let w = sub(p, *a);
                let (along, across) = (dot(w, *u), cross(*u, w));
                along >= 0.0 && along <= *len && across.abs() <= *h
            }
            Shape::Tri(a, b, c) => in_triangle(p, *a, *b, *c),
            Shape::Quad(a, b, c, d) => in_triangle(p, *a, *b, *c) || in_triangle(p, *a, *c, *d),
            Shape::Sector { c, n1, n2, h } => {
                let w = sub(p, *c);
                if norm(w) > *h {
                    return false;
                }
                let s = cross(*n1, *n2);
                s * cross(*n1, w) >= 0.0 && s * cross(w, *n2) >= 0.0 && dot(w, add(*n1, *n2)) >= 0.0
            }
            Shape::Half { c, ahead, h } => {
                let w = sub(p, *c);
                norm(w) <= *h && dot(w, *ahead) >= 0.0
            }
        }
    }

    /// Its bounding box: (low, high).
    pub fn bounds(&self) -> (P, P) {
        let points: Vec<P> = match self {
            Shape::Rect { a, u, len, h } => {
                let n = (-u.1, u.0);
                let b = add(*a, mul(*u, *len));
                vec![
                    add(*a, mul(n, *h)),
                    sub(*a, mul(n, *h)),
                    add(b, mul(n, *h)),
                    sub(b, mul(n, *h)),
                ]
            }
            Shape::Tri(a, b, c) => vec![*a, *b, *c],
            Shape::Quad(a, b, c, d) => vec![*a, *b, *c, *d],
            Shape::Sector { c, h, .. } | Shape::Half { c, h, .. } => {
                vec![(c.0 - h, c.1 - h), (c.0 + h, c.1 + h)]
            }
        };
        let mut low = (f64::INFINITY, f64::INFINITY);
        let mut high = (f64::NEG_INFINITY, f64::NEG_INFINITY);
        for p in points {
            low = (low.0.min(p.0), low.1.min(p.1));
            high = (high.0.max(p.0), high.1.max(p.1));
        }
        (low, high)
    }
}

/// The turn at `v` from unit `d1` to `d2`: the join on the outer side,
/// or for a sweep the pen's sector on both sides, its normal turning
/// about the vertex.
fn turn_shapes(
    out: &mut Vec<Shape>,
    v: P,
    (d1, d2): (P, P),
    kind: Kind,
    stroke: &Stroke<'_>,
    h: f64,
) {
    if d1 == d2 {
        return;
    }
    let (c, cosine) = (cross(d1, d2), dot(d1, d2));
    let sweep = kind == Kind::Sweep;
    if c == 0.0 {
        // In line: nothing ahead; a reversal is beveled (nothing) under
        // miter and bevel, a half disc round, the whole disc swept.
        if cosine < 0.0 && (stroke.join == Join::Round || sweep) {
            out.push(Shape::Half { c: v, ahead: d1, h });
            if sweep {
                let ahead = mul(d1, -1.0);
                out.push(Shape::Half { c: v, ahead, h });
            }
        }
        return;
    }
    let outer = |d: P| if c > 0.0 { (d.1, -d.0) } else { (-d.1, d.0) };
    let (n1, n2) = (outer(d1), outer(d2));
    let (a, b) = (add(v, mul(n1, h)), add(v, mul(n2, h)));
    if sweep {
        out.push(Shape::Sector { c: v, n1, n2, h });
        let (n1, n2) = (mul(n1, -1.0), mul(n2, -1.0));
        out.push(Shape::Sector { c: v, n1, n2, h });
        return;
    }
    match stroke.join {
        Join::Bevel => out.push(Shape::Tri(v, a, b)),
        Join::Round => out.push(Shape::Sector { c: v, n1, n2, h }),
        Join::Miter => {
            // §13.5.7: a miter if 1 / sin(θ / 2) <= stroke-miterlimit,
            // θ the angle between the segments, π less the turn.
            let turn = c.abs().atan2(cosine);
            let ratio = 1.0 / (turn / 2.0).cos();
            if ratio <= stroke.miter_limit {
                let bisector = unit(add(n1, n2)).unwrap_or(n1);
                let tip = add(v, mul(bisector, h * ratio));
                out.push(Shape::Quad(v, a, tip, b));
            } else {
                out.push(Shape::Tri(v, a, b));
            }
        }
    }
}

fn cap_shapes(out: &mut Vec<Shape>, c: P, ahead: P, cap: Cap, h: f64) {
    match cap {
        Cap::Butt => {}
        Cap::Round => out.push(Shape::Half { c, ahead, h }),
        Cap::Square => out.push(Shape::Rect {
            a: c,
            u: ahead,
            len: h,
            h,
        }),
    }
}

fn piece_shapes(piece: &Piece, stroke: &Stroke<'_>, out: &mut Vec<Shape>) {
    let h = stroke.width / 2.0;
    let mut at = piece.start;
    let (mut dir, mut first): (Option<P>, Option<P>) = (None, None);
    for ev in &piece.evs {
        match *ev {
            Ev::Turn(u, kind) => {
                match dir {
                    Some(from) => turn_shapes(out, at, (from, u), kind, stroke, h),
                    None => first = Some(u),
                }
                dir = Some(u);
            }
            Ev::Adv(q) => {
                let len = norm(sub(q, at));
                if let (true, Some(u)) = (len > 0.0, dir) {
                    out.push(Shape::Rect { a: at, u, len, h });
                }
                at = q;
            }
        }
    }
    let (Some(first), Some(last)) = (first, dir) else {
        return;
    };
    if piece.looped {
        turn_shapes(out, at, (last, first), Kind::Join, stroke, h);
    } else {
        cap_shapes(out, piece.start, mul(first, -1.0), stroke.cap, h);
        cap_shapes(out, at, last, stroke.cap, h);
    }
}

/// The stroke's pieces, each cubic in `steps` steps.
pub fn shapes(path: &[Segment], stroke: &Stroke<'_>, steps: usize) -> Vec<Shape> {
    let mut out = vec![];
    if stroke.width.is_nan() || stroke.width <= 0.0 {
        return out;
    }
    let h = stroke.width / 2.0;
    let subs = subpaths(path, steps);
    let turns = |s: &Sub| -> Vec<P> {
        s.evs
            .iter()
            .filter_map(|e| match e {
                Ev::Turn(u, _) => Some(*u),
                Ev::Adv(_) => None,
            })
            .collect()
    };
    for (i, s) in subs.iter().enumerate() {
        let total = path_length(s);
        if !s.evs.iter().any(|e| matches!(e, Ev::Adv(_))) {
            // A zero-length subpath (§13.5.4): nothing butt or after a
            // lone moveto; a dot when its start is in a dash. A square
            // one lies along the direction at the end of the closest
            // segment before it, else at the start of the closest after
            // it, else the x axis (paths §9.4).
            let on = !dash_positions(0.0, stroke.dashes, stroke.dash_offset).is_empty();
            if s.drew && on && stroke.cap != Cap::Butt {
                let before = subs[..i]
                    .iter()
                    .rev()
                    .find_map(|s| turns(s).last().copied());
                let after = subs[i + 1..].iter().find_map(|s| turns(s).first().copied());
                let u = before.or(after).unwrap_or((1.0, 0.0));
                cap_shapes(&mut out, s.start, u, stroke.cap, h);
                cap_shapes(&mut out, s.start, mul(u, -1.0), stroke.cap, h);
            }
            continue;
        }
        let positions = dash_positions(total, stroke.dashes, stroke.dash_offset);
        let mut pieces: Vec<Piece> = positions
            .iter()
            .filter_map(|&(from, to)| extract(s, from, to, total))
            .collect();
        if s.closed && !pieces.is_empty() {
            // A closed subpath in a dash at both its start and its end
            // joins the last dash to the first across the start.
            let starts_on = positions.first().is_some_and(|p| p.0 == 0.0);
            let ends_on = positions.last().is_some_and(|p| p.1 >= total - 1e-9);
            if starts_on && ends_on {
                if pieces.len() == 1 {
                    pieces[0].looped = true;
                } else {
                    let first = pieces.remove(0);
                    if let (Some(last), Some(Ev::Turn(u, _))) =
                        (pieces.last_mut(), first.evs.first())
                    {
                        last.evs.push(Ev::Turn(*u, Kind::Join));
                        last.evs.extend(first.evs.iter().skip(1).copied());
                    }
                }
            }
        }
        for piece in &pieces {
            piece_shapes(piece, stroke, &mut out);
        }
    }
    out
}

/// A device point under the map's inverse.
pub fn inverse(map: &Affine) -> impl Fn(P) -> P + '_ {
    let det = map.a * map.d - map.b * map.c;
    move |(x, y): P| {
        let (x, y) = (x - map.e, y - map.f);
        (
            (map.d * x - map.c * y) / det,
            (-map.b * x + map.a * y) / det,
        )
    }
}

/// How far each way past a cell the oracle looks before calling it
/// wholly inside, or wholly outside, the stroke.
pub const GUARD: f64 = 0.2;
/// Samples each way across a guarded cell: a tenth of a pixel apart.
const GUARD_SAMPLES: usize = 14;

/// What a stroke should cover.
pub struct Expected {
    pub region: Region,
    /// Each cell's share of the stroke, 0 to 1, row by row.
    pub coverage: Vec<f64>,
    /// The cells wholly inside the union of the stroke's pieces, with
    /// `GUARD` round them: td should read these 255 (253 with rounding).
    pub inside: Vec<bool>,
    /// The cells the stroke misses by that guard: td should read 0.
    pub outside: Vec<bool>,
}

/// A stroke's pieces, ready to sample.
pub struct Oracle {
    shapes: Vec<Shape>,
    boxes: Vec<(P, P)>,
}

impl Oracle {
    pub fn new(path: &[Segment], stroke: &Stroke<'_>, steps: usize) -> Self {
        let shapes = shapes(path, stroke, steps);
        let boxes = shapes.iter().map(Shape::bounds).collect();
        Self { shapes, boxes }
    }

    pub fn pieces(&self) -> usize {
        self.shapes.len()
    }

    /// Whether a point in the path's units is in the stroke.
    pub fn hit(&self, p: P) -> bool {
        self.shapes
            .iter()
            .zip(&self.boxes)
            .any(|(shape, (lo, hi))| {
                p.0 >= lo.0 && p.0 <= hi.0 && p.1 >= lo.1 && p.1 <= hi.1 && shape.contains(p)
            })
    }

    /// The device cell at (px, py), grown by `grow` each way, sampled
    /// `n` by `n`: the share of samples in the stroke, whether any is,
    /// and whether all are.
    pub fn cell(&self, map: &Affine, px: f64, py: f64, n: usize, grow: f64) -> (f64, bool, bool) {
        let back = inverse(map);
        // The pieces whose boxes reach the cell at all.
        let (low, high) = (px - grow, px + 1.0 + grow);
        let (top, bottom) = (py - grow, py + 1.0 + grow);
        let corners = [(low, top), (high, top), (low, bottom), (high, bottom)].map(&back);
        let mut lo = (f64::INFINITY, f64::INFINITY);
        let mut hi = (f64::NEG_INFINITY, f64::NEG_INFINITY);
        for c in corners {
            lo = (lo.0.min(c.0), lo.1.min(c.1));
            hi = (hi.0.max(c.0), hi.1.max(c.1));
        }
        let near: Vec<&Shape> = self
            .shapes
            .iter()
            .zip(&self.boxes)
            .filter(|(_, (l, h))| l.0 <= hi.0 && h.0 >= lo.0 && l.1 <= hi.1 && h.1 >= lo.1)
            .map(|(shape, _)| shape)
            .collect();
        let side = 1.0 + 2.0 * grow;
        let mut hits = 0usize;
        for j in 0..n {
            for i in 0..n {
                let device = (
                    low + side * (i as f64 + 0.5) / n as f64,
                    top + side * (j as f64 + 0.5) / n as f64,
                );
                let p = back(device);
                if near.iter().any(|shape| shape.contains(p)) {
                    hits += 1;
                }
            }
        }
        (hits as f64 / (n * n) as f64, hits > 0, hits == n * n)
    }

    /// Whether the cell at device (x, y) is wholly inside the stroke,
    /// `GUARD` round it.
    pub fn inside(&self, map: &Affine, x: i32, y: i32) -> bool {
        let (px, py) = (f64::from(x), f64::from(y));
        self.cell(map, px, py, 6, 0.0).2 && self.cell(map, px, py, GUARD_SAMPLES, GUARD).2
    }

    /// Whether the stroke misses the cell at device (x, y) by `GUARD`.
    pub fn outside(&self, map: &Affine, x: i32, y: i32) -> bool {
        let (px, py) = (f64::from(x), f64::from(y));
        !self.cell(map, px, py, 6, 0.0).1 && !self.cell(map, px, py, GUARD_SAMPLES, GUARD).1
    }

    /// Whether no piece of the stroke comes within `margin` pixels of
    /// the cell at device (x, y), sampled a fifth of a pixel apart (a
    /// coarse pass first, which can only find a piece near).
    pub fn far(&self, map: &Affine, x: i32, y: i32, margin: f64) -> bool {
        let (px, py) = (f64::from(x), f64::from(y));
        let side = 1.0 + 2.0 * margin;
        !self.cell(map, px, py, side.ceil() as usize, margin).1
            && !self
                .cell(map, px, py, (side * 5.0).ceil() as usize, margin)
                .1
    }

    /// Every cell of `area`: its share from `samples` by `samples`
    /// points, and the two guarded masks.
    pub fn expected(&self, map: &Affine, area: Region, samples: usize) -> Expected {
        let cells = ((area.right - area.left) * (area.bottom - area.top)) as usize;
        let mut expected = Expected {
            region: area,
            coverage: Vec::with_capacity(cells),
            inside: Vec::with_capacity(cells),
            outside: Vec::with_capacity(cells),
        };
        for y in area.top..area.bottom {
            for x in area.left..area.right {
                let (px, py) = (f64::from(x), f64::from(y));
                let (share, any, all) = self.cell(map, px, py, samples, 0.0);
                expected.coverage.push(share);
                expected
                    .inside
                    .push(all && self.cell(map, px, py, GUARD_SAMPLES, GUARD).2);
                expected
                    .outside
                    .push(!any && !self.cell(map, px, py, GUARD_SAMPLES, GUARD).1);
            }
        }
        expected
    }
}

/// What `stroke` should cover of `area` along `path` under `map`: each
/// cell's share from 8 by 8 samples, and the guarded masks.
pub fn expected(path: &[Segment], map: &Affine, stroke: &Stroke<'_>, area: Region) -> Expected {
    Oracle::new(path, stroke, CURVE_STEPS).expected(map, area, 8)
}

/// The cells of `canvas` wholly inside the stroke by `inside` that read
/// under 253: how many, the least, and the first, in device cells.
pub fn holes(
    canvas: &Canvas,
    inside: impl Fn(i32, i32) -> bool,
) -> (usize, u8, Option<(i32, i32)>) {
    let r = canvas.region;
    let (mut count, mut least, mut first) = (0, 255u8, None);
    for y in r.top..r.bottom {
        for x in r.left..r.right {
            let a = canvas.at(x, y);
            if a < 253 && inside(x, y) {
                count += 1;
                least = least.min(a);
                first.get_or_insert((x, y));
            }
        }
    }
    (count, least, first)
}

/// `holes` against the oracle's guarded mask. A cell it would report is
/// sampled again 64 by 64 first: dashes of lines that overlap leave
/// slivers between them thinner than the mask's tenth of a pixel, and a
/// cell crossed by one is not wholly inside (two such cells in 6,000
/// dashed cases read 237 and 243 at 29b06a667, rightly).
pub fn holes_by(canvas: &Canvas, oracle: &Oracle, map: &Affine) -> (usize, u8, Option<(i32, i32)>) {
    holes(canvas, |x, y| {
        oracle.inside(map, x, y) && oracle.cell(map, f64::from(x), f64::from(y), 64, GUARD).2
    })
}

// ------------------------------------------- the perpendicular sweep

/// The pen's normal swept along true cubics, butt at both ends: a
/// point of the path's units is in the stroke when, at some t, it lies
/// on the normal at P(t) within the half width (§13.5.7's shape for a
/// segment). Each cubic is sampled at `steps` parameters, its tangent
/// analytic. A cusp, where the tangent vanishes and flips, reads as the
/// whole disc there.
pub struct Sweep {
    samples: Vec<Vec<(P, P)>>,
    half: f64,
}

impl Sweep {
    pub fn new(cubics: &[[P; 4]], half: f64, steps: usize) -> Self {
        let samples = cubics
            .iter()
            .map(|&cubic| {
                (0..=steps)
                    .map(|i| {
                        let t = i as f64 / steps as f64;
                        (cubic_at(cubic, t), cubic_tangent(cubic, t))
                    })
                    .collect()
            })
            .collect();
        Self { samples, half }
    }

    pub fn hit(&self, p: P) -> bool {
        let foot = |(q, d): (P, P)| dot(sub(p, q), d);
        self.samples.iter().any(|cubic| {
            cubic.windows(2).any(|pair| {
                let (f, g) = (foot(pair[0]), foot(pair[1]));
                if f.signum() == g.signum() && f != 0.0 {
                    return false;
                }
                let s = if f == g { 0.0 } else { f / (f - g) };
                let q = add(pair[0].0, mul(sub(pair[1].0, pair[0].0), s));
                norm(sub(p, q)) <= self.half
            })
        })
    }

    /// The device cell at (px, py) grown by `grow`, sampled `n` by `n`:
    /// its share, whether any sample is in the sweep, and whether all.
    pub fn cell(&self, map: &Affine, px: f64, py: f64, n: usize, grow: f64) -> (f64, bool, bool) {
        let back = inverse(map);
        let side = 1.0 + 2.0 * grow;
        let mut hits = 0usize;
        for j in 0..n {
            for i in 0..n {
                let device = (
                    px - grow + side * (i as f64 + 0.5) / n as f64,
                    py - grow + side * (j as f64 + 0.5) / n as f64,
                );
                if self.hit(back(device)) {
                    hits += 1;
                }
            }
        }
        (hits as f64 / (n * n) as f64, hits > 0, hits == n * n)
    }
}

/// A path's cubics as the sweep takes them: one a `Cubic`, from a
/// `Move`.
pub fn cubics_of(path: &[Segment]) -> Vec<[P; 4]> {
    let mut at = (0.0, 0.0);
    let mut cubics = vec![];
    for segment in path {
        match *segment {
            Segment::Move(p) => at = wide(p),
            Segment::Cubic(a, b, q) => {
                cubics.push([at, wide(a), wide(b), wide(q)]);
                at = wide(q);
            }
            _ => panic!("cubics only"),
        }
    }
    cubics
}

// ------------------------------------------------------------- paths

/// The control distance of a quarter circle's cubic, over its radius.
pub const K: f64 = 0.552_284_749_8;

/// The first `quarters` quarters of a circle of four cubics about
/// (cx, cy), from (cx + r, cy) through (cx, cy + r); closed at four.
pub fn arc(cx: f64, cy: f64, r: f64, quarters: usize) -> Vec<Segment> {
    let k = K * r;
    let p = |x: f64, y: f64| ((cx + x) as f32, (cy + y) as f32);
    let all = [
        Segment::Cubic(p(r, k), p(k, r), p(0.0, r)),
        Segment::Cubic(p(-k, r), p(-r, k), p(-r, 0.0)),
        Segment::Cubic(p(-r, -k), p(-k, -r), p(0.0, -r)),
        Segment::Cubic(p(k, -r), p(r, -k), p(r, 0.0)),
    ];
    let mut path = vec![Segment::Move(p(r, 0.0))];
    path.extend(all.iter().take(quarters).copied());
    if quarters >= 4 {
        path.push(Segment::Close);
    }
    path
}

pub fn circle(cx: f64, cy: f64, r: f64) -> Vec<Segment> {
    arc(cx, cy, r, 4)
}

/// A closed regular polygon of `n` corners on the circle of radius `r`
/// about (cx, cy), the first at `phase` radians.
pub fn polygon(cx: f64, cy: f64, r: f64, n: usize, phase: f64) -> Vec<Segment> {
    let mut path = vec![];
    for i in 0..n {
        let t = phase + std::f64::consts::TAU * i as f64 / n as f64;
        let p = ((cx + r * t.cos()) as f32, (cy + r * t.sin()) as f32);
        path.push(if i == 0 {
            Segment::Move(p)
        } else {
            Segment::Line(p)
        });
    }
    path.push(Segment::Close);
    path
}

/// Whether a point at (dx, dy) from the centre of `arc(.., r, quarters)`
/// is in its stroke of half width `h`, butt at both ends, each bound
/// drawn in by `shrink` (negative lets it out): the pen's normals all
/// pass through the centre, so the stroke is the ring's part between
/// the arc's end angles and, where h > r, the sector of radius h - r
/// opposite it. In closed form, for the true circle; the cubics stray
/// under 0.03% of the radius from it.
pub fn in_arc_stroke(r: f64, h: f64, quarters: usize, (dx, dy): P, shrink: f64) -> bool {
    let d = dx.hypot(dy);
    let span = std::f64::consts::FRAC_PI_2 * quarters as f64;
    // The angle from the arc's start, the way it runs, in [0, τ).
    let angle = dy.atan2(dx).rem_euclid(std::f64::consts::TAU);
    // An angular bound drawn in by `shrink` of arc at this distance.
    let slack = if d > 0.0 { shrink / d } else { 0.0 };
    let within = |a: f64| quarters >= 4 || (a >= slack && a <= span - slack);
    let near = within(angle) && d <= r + h - shrink && d >= r - h + shrink;
    let opposite = (angle + std::f64::consts::PI).rem_euclid(std::f64::consts::TAU);
    let far = h > r && within(opposite) && d <= h - r - shrink;
    near || far || (quarters >= 4 && h > r && d <= r + h - shrink)
}

/// Whether the device cell (x, y) is wholly inside, by `GUARD`, the
/// stroke of `arc(cx, cy, r, quarters)` at half width `h`, under no map.
pub fn cell_in_arc_stroke(r: f64, h: f64, quarters: usize, centre: P, x: i32, y: i32) -> bool {
    let n = GUARD_SAMPLES;
    let side = 1.0 + 2.0 * GUARD;
    (0..n * n).all(|k| {
        let (i, j) = (k % n, k / n);
        let px = f64::from(x) - GUARD + side * (i as f64 + 0.5) / n as f64;
        let py = f64::from(y) - GUARD + side * (j as f64 + 0.5) / n as f64;
        in_arc_stroke(r, h, quarters, (px - centre.0, py - centre.1), 0.05)
    })
}

/// The radius of a quarter circle's cubic at each of 2049 angles across
/// the quarter: the curve a stroked `circle` is the band about.
pub fn quarter_radii(r: f64) -> Vec<f64> {
    let quarter = [(r, 0.0), (r, K * r), (K * r, r), (0.0, r)];
    (0..=2048)
        .map(|i| {
            let theta = std::f64::consts::FRAC_PI_2 * f64::from(i) / 2048.0;
            let (mut lo, mut hi) = (0.0f64, 1.0f64);
            for _ in 0..50 {
                let mid = 0.5 * (lo + hi);
                let q = cubic_at(quarter, mid);
                if q.1.atan2(q.0) < theta {
                    lo = mid;
                } else {
                    hi = mid;
                }
            }
            norm(cubic_at(quarter, 0.5 * (lo + hi)))
        })
        .collect()
}

/// The cubic circle's radius toward (dx, dy), from `quarter_radii`.
pub fn radius_toward(table: &[f64], (dx, dy): P) -> f64 {
    let theta = dy.abs().atan2(dx.abs());
    let theta = if (dx >= 0.0) == (dy >= 0.0) {
        theta
    } else {
        std::f64::consts::FRAC_PI_2 - theta
    };
    let f = theta / std::f64::consts::FRAC_PI_2 * 2048.0;
    let i = (f as usize).min(2047);
    table[i] + (table[i + 1] - table[i]) * (f - i as f64)
}

/// A map of one of eight kinds (identity, scales, a rotation, mirrors,
/// a skew, any with a determinant past a half), placed near (16, 16).
pub fn random_map(rng: &mut Rng) -> Affine {
    let (a, b, c, d) = match rng.below(8) {
        0 => (1.0, 0.0, 0.0, 1.0),
        1 => {
            let s = rng.range(0.4, 4.0);
            (s, 0.0, 0.0, s)
        }
        2 => (rng.range(0.4, 4.0), 0.0, 0.0, rng.range(0.4, 4.0)),
        3 => {
            let t = rng.range(0.0, std::f64::consts::TAU);
            (t.cos(), t.sin(), -t.sin(), t.cos())
        }
        4 => (-1.0, 0.0, 0.0, 1.0),
        5 => (1.0, 0.0, 0.0, -1.0),
        6 => (1.0, rng.range(-0.8, 0.8), rng.range(-0.8, 0.8), 1.0),
        _ => loop {
            let m = (
                rng.range(-3.0, 3.0),
                rng.range(-3.0, 3.0),
                rng.range(-3.0, 3.0),
                rng.range(-3.0, 3.0),
            );
            if (m.0 * m.3 - m.1 * m.2).abs() > 0.5 {
                break m;
            }
        },
    };
    Affine {
        a,
        b,
        c,
        d,
        e: rng.range(10.0, 22.0),
        f: rng.range(10.0, 22.0),
    }
}

/// The point of the path's units that `map` puts at device `d`, as the
/// f32 a `Segment` holds.
pub fn user_for(map: &Affine, d: P) -> (f32, f32) {
    let p = inverse(map)(d);
    (p.0 as f32, p.1 as f32)
}

static UNLIMITED: td_alloc::Alloc = td_alloc::Alloc::UNLIMITED;
