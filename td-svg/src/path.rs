//! Path data (SVG 2 §9.3 and its grammar), the basic shapes as paths,
//! arcs as cubics (SVG 2 appendix B.2.4), and a path's bounding box.

use crate::model::{Point, Rect, Segment};
use crate::number::{clamp, Scanner, MAX_COORDINATE};
use crate::{Error, Limit, Work, MAX_SEGMENTS};
use td_alloc::BudgetVec;

/// Where segments go: the drawing's list, its count bounded drawing-wide,
/// each one charged.
pub(crate) struct Sink<'a> {
    pub(crate) segments: &'a mut BudgetVec<Segment>,
    pub(crate) work: &'a Work,
}

impl Sink<'_> {
    pub(crate) fn add(&mut self, segment: Segment) -> Result<(), Error> {
        if self.segments.len() >= MAX_SEGMENTS {
            return Err(Error::Limit(Limit::Segments));
        }
        self.work.charge(1)?;
        self.segments.try_push(segment).map_err(|_| Error::Memory)
    }
}

/// Every point a drawing holds is clamped here (DESIGN.md §3).
fn point(x: f64, y: f64) -> Point {
    (clamp(x) as f32, clamp(y) as f32)
}

/// What one command reads.
#[derive(Clone, Copy, PartialEq)]
enum Command {
    Move,
    Line,
    Horizontal,
    Vertical,
    Cubic,
    SmoothCubic,
    Quad,
    SmoothQuad,
    ArcTo,
    Close,
}

fn command(byte: u8) -> Option<(Command, bool)> {
    let relative = byte.is_ascii_lowercase();
    let command = match byte.to_ascii_uppercase() {
        b'M' => Command::Move,
        b'L' => Command::Line,
        b'H' => Command::Horizontal,
        b'V' => Command::Vertical,
        b'C' => Command::Cubic,
        b'S' => Command::SmoothCubic,
        b'Q' => Command::Quad,
        b'T' => Command::SmoothQuad,
        b'A' => Command::ArcTo,
        b'Z' => Command::Close,
        _ => return None,
    };
    Some((command, relative))
}

fn arity(command: Command) -> usize {
    match command {
        Command::Close => 0,
        Command::Horizontal | Command::Vertical => 1,
        Command::Move | Command::Line | Command::SmoothQuad => 2,
        Command::SmoothCubic | Command::Quad => 4,
        Command::Cubic => 6,
        Command::ArcTo => 7,
    }
}

/// One command's arguments, or none if they are not all there.
fn arguments(scan: &mut Scanner<'_>, command: Command, out: &mut [f64; 7]) -> Option<()> {
    for index in 0..arity(command) {
        if index > 0 {
            scan.skip_comma_wsp();
        }
        let slot = out.get_mut(index)?;
        *slot = if command == Command::ArcTo && matches!(index, 3 | 4) {
            f64::from(u8::from(scan.flag()?))
        } else {
            scan.number()?
        };
    }
    Some(())
}

/// The path state a command continues from.
struct Pen {
    current: (f64, f64),
    start: (f64, f64),
    /// The last control point of a cubic or quad just drawn, for `S` or
    /// `T`'s reflection.
    cubic: Option<(f64, f64)>,
    quad: Option<(f64, f64)>,
    /// A command after `Z` begins its subpath at the closed one's start.
    closed: bool,
}

/// `d`, drawn into `sink` up to the end or its first error, as SVG 2's
/// error handling asks: what parsed before it is kept. Only a bound or
/// memory refuses.
pub(crate) fn data(d: &str, sink: &mut Sink<'_>) -> Result<(), Error> {
    let mut scan = Scanner::new(d);
    scan.skip_wsp();
    let mut pen = Pen {
        current: (0.0, 0.0),
        start: (0.0, 0.0),
        cubic: None,
        quad: None,
        closed: false,
    };
    let mut last: Option<(Command, bool)> = None;
    let mut args = [0.0; 7];
    let mut comma = false;
    loop {
        scan.skip_wsp();
        let Some(byte) = scan.peek() else {
            return Ok(());
        };
        let (command, relative) = match command(byte) {
            // A comma separates arguments, never commands.
            Some(_) if comma => return Ok(()),
            Some(found) => {
                scan.bump();
                found
            }
            // Repeated arguments: a moveto's are linetos.
            None if scan.at_number() => match last {
                Some((Command::Move, relative)) => (Command::Line, relative),
                Some((Command::Close, _)) | None => return Ok(()),
                Some(found) => found,
            },
            None => return Ok(()),
        };
        if last.is_none() && command != Command::Move {
            return Ok(());
        }
        scan.skip_wsp();
        if arguments(&mut scan, command, &mut args).is_none() {
            return Ok(());
        }
        draw(command, relative, args, &mut pen, sink)?;
        last = Some((command, relative));
        comma = command != Command::Close && scan.skip_comma_wsp();
    }
}

fn draw(
    command: Command,
    relative: bool,
    [a0, a1, a2, a3, a4, a5, a6]: [f64; 7],
    pen: &mut Pen,
    sink: &mut Sink<'_>,
) -> Result<(), Error> {
    let (cx, cy) = pen.current;
    // The pen moves only to points a drawing may hold.
    let at = |x: f64, y: f64| {
        let (x, y) = if relative { (cx + x, cy + y) } else { (x, y) };
        (clamp(x), clamp(y))
    };
    if pen.closed && command != Command::Move && command != Command::Close {
        sink.add(Segment::Move(point(pen.start.0, pen.start.1)))?;
    }
    pen.closed = false;
    let (mut cubic, mut quad) = (None, None);
    match command {
        Command::Move => {
            let (x, y) = at(a0, a1);
            sink.add(Segment::Move(point(x, y)))?;
            pen.current = (x, y);
            pen.start = (x, y);
        }
        Command::Line | Command::Horizontal | Command::Vertical => {
            let (x, y) = match command {
                Command::Horizontal => (clamp(if relative { cx + a0 } else { a0 }), cy),
                Command::Vertical => (cx, clamp(if relative { cy + a0 } else { a0 })),
                _ => at(a0, a1),
            };
            sink.add(Segment::Line(point(x, y)))?;
            pen.current = (x, y);
        }
        Command::Cubic | Command::SmoothCubic => {
            let (c1, c2, end) = if command == Command::Cubic {
                (at(a0, a1), at(a2, a3), at(a4, a5))
            } else {
                let c1 = pen
                    .cubic
                    .map_or((cx, cy), |(x, y)| (2.0 * cx - x, 2.0 * cy - y));
                (c1, at(a0, a1), at(a2, a3))
            };
            sink.add(Segment::Cubic(
                point(c1.0, c1.1),
                point(c2.0, c2.1),
                point(end.0, end.1),
            ))?;
            pen.current = end;
            cubic = Some(c2);
        }
        Command::Quad | Command::SmoothQuad => {
            let (c, end) = if command == Command::Quad {
                (at(a0, a1), at(a2, a3))
            } else {
                let c = pen
                    .quad
                    .map_or((cx, cy), |(x, y)| (2.0 * cx - x, 2.0 * cy - y));
                (c, at(a0, a1))
            };
            sink.add(Segment::Quad(point(c.0, c.1), point(end.0, end.1)))?;
            pen.current = end;
            quad = Some(c);
        }
        Command::ArcTo => {
            let end = at(a5, a6);
            arc((cx, cy), (a0, a1), a2, a3 != 0.0, a4 != 0.0, end, sink)?;
            pen.current = end;
        }
        Command::Close => {
            sink.add(Segment::Close)?;
            pen.current = pen.start;
            pen.closed = true;
        }
    }
    pen.cubic = cubic;
    pen.quad = quad;
    Ok(())
}

/// An elliptical arc from `from` to `to` as at most four cubics, each at
/// most a quarter turn (SVG 2 B.2.4's conversion, its radii corrected).
fn arc(
    from: (f64, f64),
    (rx, ry): (f64, f64),
    rotation: f64,
    large: bool,
    sweep: bool,
    to: (f64, f64),
    sink: &mut Sink<'_>,
) -> Result<(), Error> {
    if from == to {
        return Ok(());
    }
    let (mut rx, mut ry) = (rx.abs(), ry.abs());
    if rx == 0.0 || ry == 0.0 {
        return sink.add(Segment::Line(point(to.0, to.1)));
    }
    let (sin, cos) = rotation.to_radians().sin_cos();
    let (dx, dy) = ((from.0 - to.0) / 2.0, (from.1 - to.1) / 2.0);
    let x1 = cos * dx + sin * dy;
    let y1 = -sin * dx + cos * dy;
    let lambda = (x1 * x1) / (rx * rx) + (y1 * y1) / (ry * ry);
    if lambda > 1.0 {
        let scale = lambda.sqrt();
        rx *= scale;
        ry *= scale;
    }
    // Radii past what a drawing holds are out of range, a line.
    if !(rx <= MAX_COORDINATE && ry <= MAX_COORDINATE) {
        return sink.add(Segment::Line(point(to.0, to.1)));
    }
    let numerator = rx * rx * ry * ry - rx * rx * y1 * y1 - ry * ry * x1 * x1;
    let denominator = rx * rx * y1 * y1 + ry * ry * x1 * x1;
    let mut root = if denominator == 0.0 {
        0.0
    } else {
        (numerator / denominator).max(0.0).sqrt()
    };
    if large == sweep {
        root = -root;
    }
    let cx1 = root * rx * y1 / ry;
    let cy1 = -root * ry * x1 / rx;
    let center = (
        cos * cx1 - sin * cy1 + (from.0 + to.0) / 2.0,
        sin * cx1 + cos * cy1 + (from.1 + to.1) / 2.0,
    );
    let angle = |ux: f64, uy: f64, vx: f64, vy: f64| {
        let dot = ux * vx + uy * vy;
        let len = (ux * ux + uy * uy).sqrt() * (vx * vx + vy * vy).sqrt();
        let mut a = (dot / len).clamp(-1.0, 1.0).acos();
        if ux * vy - uy * vx < 0.0 {
            a = -a;
        }
        a
    };
    let (ux, uy) = ((x1 - cx1) / rx, (y1 - cy1) / ry);
    let (vx, vy) = ((-x1 - cx1) / rx, (-y1 - cy1) / ry);
    let start = angle(1.0, 0.0, ux, uy);
    let mut delta = angle(ux, uy, vx, vy);
    let tau = core::f64::consts::TAU;
    if !sweep && delta > 0.0 {
        delta -= tau;
    } else if sweep && delta < 0.0 {
        delta += tau;
    }
    if !(start.is_finite() && delta.is_finite()) {
        return sink.add(Segment::Line(point(to.0, to.1)));
    }
    // ceil() clamped to [1, 4], which core lacks yet; quarter is finite.
    let quarter = delta.abs() / core::f64::consts::FRAC_PI_2;
    let pieces = if quarter <= 1.0 {
        1.0
    } else if quarter <= 2.0 {
        2.0
    } else if quarter <= 3.0 {
        3.0
    } else {
        4.0
    };
    let step = delta / pieces;
    let k = 4.0 / 3.0 * (step / 4.0).tan();
    let on = |theta: f64| {
        let (s, c) = theta.sin_cos();
        let (x, y) = (rx * c, ry * s);
        (center.0 + cos * x - sin * y, center.1 + sin * x + cos * y)
    };
    let tangent = |theta: f64| {
        let (s, c) = theta.sin_cos();
        let (x, y) = (-rx * s, ry * c);
        (cos * x - sin * y, sin * x + cos * y)
    };
    let mut theta = start;
    for piece in 0..pieces as usize {
        let next = theta + step;
        let (p0, p3) = (on(theta), on(next));
        let (t0, t3) = (tangent(theta), tangent(next));
        let c1 = (p0.0 + k * t0.0, p0.1 + k * t0.1);
        let c2 = (p3.0 - k * t3.0, p3.1 - k * t3.1);
        // The last ends exactly where the arc does.
        let end = if piece + 1 == pieces as usize { to } else { p3 };
        sink.add(Segment::Cubic(
            point(c1.0, c1.1),
            point(c2.0, c2.1),
            point(end.0, end.1),
        ))?;
        theta = next;
    }
    Ok(())
}

/// The kappa a quarter circle's cubic control points sit at.
const KAPPA: f64 = 0.552_284_749_830_793_6;

/// A rectangle, its corners rounded by `rx` and `ry` (already resolved
/// and clamped), clockwise from its top left.
pub(crate) fn rect(
    (x, y, w, h): (f64, f64, f64, f64),
    (rx, ry): (f64, f64),
    sink: &mut Sink<'_>,
) -> Result<(), Error> {
    if rx <= 0.0 || ry <= 0.0 {
        sink.add(Segment::Move(point(x, y)))?;
        sink.add(Segment::Line(point(x + w, y)))?;
        sink.add(Segment::Line(point(x + w, y + h)))?;
        sink.add(Segment::Line(point(x, y + h)))?;
        return sink.add(Segment::Close);
    }
    let (kx, ky) = (rx * KAPPA, ry * KAPPA);
    let (right, bottom) = (x + w, y + h);
    sink.add(Segment::Move(point(x + rx, y)))?;
    sink.add(Segment::Line(point(right - rx, y)))?;
    sink.add(Segment::Cubic(
        point(right - rx + kx, y),
        point(right, y + ry - ky),
        point(right, y + ry),
    ))?;
    sink.add(Segment::Line(point(right, bottom - ry)))?;
    sink.add(Segment::Cubic(
        point(right, bottom - ry + ky),
        point(right - rx + kx, bottom),
        point(right - rx, bottom),
    ))?;
    sink.add(Segment::Line(point(x + rx, bottom)))?;
    sink.add(Segment::Cubic(
        point(x + rx - kx, bottom),
        point(x, bottom - ry + ky),
        point(x, bottom - ry),
    ))?;
    sink.add(Segment::Line(point(x, y + ry)))?;
    sink.add(Segment::Cubic(
        point(x, y + ry - ky),
        point(x + rx - kx, y),
        point(x + rx, y),
    ))?;
    sink.add(Segment::Close)
}

/// An ellipse as four cubics, clockwise from its rightmost point.
pub(crate) fn ellipse(
    (cx, cy): (f64, f64),
    (rx, ry): (f64, f64),
    sink: &mut Sink<'_>,
) -> Result<(), Error> {
    let (kx, ky) = (rx * KAPPA, ry * KAPPA);
    sink.add(Segment::Move(point(cx + rx, cy)))?;
    sink.add(Segment::Cubic(
        point(cx + rx, cy + ky),
        point(cx + kx, cy + ry),
        point(cx, cy + ry),
    ))?;
    sink.add(Segment::Cubic(
        point(cx - kx, cy + ry),
        point(cx - rx, cy + ky),
        point(cx - rx, cy),
    ))?;
    sink.add(Segment::Cubic(
        point(cx - rx, cy - ky),
        point(cx - kx, cy - ry),
        point(cx, cy - ry),
    ))?;
    sink.add(Segment::Cubic(
        point(cx + kx, cy - ry),
        point(cx + rx, cy - ky),
        point(cx + rx, cy),
    ))?;
    sink.add(Segment::Close)
}

/// `points` as a polyline, closed for a polygon: pairs up to the first
/// error, an odd last number dropped (SVG 2 §10.6).
pub(crate) fn points(text: &str, close: bool, sink: &mut Sink<'_>) -> Result<(), Error> {
    let mut scan = Scanner::new(text);
    scan.skip_wsp();
    let mut first = true;
    while !scan.done() {
        let Some(x) = scan.number() else {
            break;
        };
        scan.skip_comma_wsp();
        let Some(y) = scan.number() else {
            break;
        };
        scan.skip_comma_wsp();
        let at = point(x, y);
        sink.add(if first {
            Segment::Move(at)
        } else {
            Segment::Line(at)
        })?;
        first = false;
    }
    if close && !first {
        sink.add(Segment::Close)?;
    }
    Ok(())
}

/// Where a quadratic or cubic Bézier is extreme in one axis, `t` strictly
/// between 0 and 1.
fn extrema(p: &[f32], mut keep: impl FnMut(f32)) {
    match *p {
        [p0, p1, p2] => {
            let denominator = p0 - 2.0 * p1 + p2;
            if denominator != 0.0 {
                keep((p0 - p1) / denominator);
            }
        }
        [p0, p1, p2, p3] => {
            // The derivative's quadratic a t² + b t + c.
            let a = -p0 + 3.0 * p1 - 3.0 * p2 + p3;
            let b = 2.0 * (p0 - 2.0 * p1 + p2);
            let c = p1 - p0;
            if a.abs() < 1e-12 {
                if b != 0.0 {
                    keep(-c / b);
                }
                return;
            }
            let discriminant = b * b - 4.0 * a * c;
            if discriminant >= 0.0 {
                let root = discriminant.sqrt();
                keep((-b + root) / (2.0 * a));
                keep((-b - root) / (2.0 * a));
            }
        }
        _ => {}
    }
}

fn bezier(p: &[f32], t: f32) -> f32 {
    let u = 1.0 - t;
    match *p {
        [p0, p1, p2] => u * u * p0 + 2.0 * u * t * p1 + t * t * p2,
        [p0, p1, p2, p3] => {
            u * u * u * p0 + 3.0 * u * u * t * p1 + 3.0 * u * t * t * p2 + t * t * t * p3
        }
        _ => 0.0,
    }
}

/// The geometry's bounding box: curves by their extremes, not their
/// control points. None for a path with no segment past a move.
pub(crate) fn bounds(segments: &[Segment]) -> Option<Rect> {
    let (mut left, mut top) = (f32::INFINITY, f32::INFINITY);
    let (mut right, mut bottom) = (f32::NEG_INFINITY, f32::NEG_INFINITY);
    let mut take = |(x, y): Point| {
        (left, top) = (left.min(x), top.min(y));
        (right, bottom) = (right.max(x), bottom.max(y));
    };
    let mut current = (0.0, 0.0);
    let mut start = (0.0, 0.0);
    let mut drawn = false;
    for segment in segments {
        match *segment {
            Segment::Move(to) => {
                current = to;
                start = to;
            }
            Segment::Line(to) => {
                take(current);
                take(to);
                current = to;
                drawn = true;
            }
            Segment::Quad(c, to) => {
                take(current);
                take(to);
                for axis in 0..2 {
                    let pick = |p: Point| if axis == 0 { p.0 } else { p.1 };
                    let ps = [pick(current), pick(c), pick(to)];
                    extrema(&ps, |t| {
                        if t > 0.0 && t < 1.0 {
                            let x = bezier(&[current.0, c.0, to.0], t);
                            let y = bezier(&[current.1, c.1, to.1], t);
                            take((x, y));
                        }
                    });
                }
                current = to;
                drawn = true;
            }
            Segment::Cubic(c1, c2, to) => {
                take(current);
                take(to);
                for axis in 0..2 {
                    let pick = |p: Point| if axis == 0 { p.0 } else { p.1 };
                    let ps = [pick(current), pick(c1), pick(c2), pick(to)];
                    extrema(&ps, |t| {
                        if t > 0.0 && t < 1.0 {
                            let x = bezier(&[current.0, c1.0, c2.0, to.0], t);
                            let y = bezier(&[current.1, c1.1, c2.1, to.1], t);
                            take((x, y));
                        }
                    });
                }
                current = to;
                drawn = true;
            }
            // A closed subpath of no length is still one: a cap
            // draws it as a dot.
            Segment::Close => {
                take(current);
                take(start);
                current = start;
                drawn = true;
            }
        }
    }
    (drawn && left.is_finite() && top.is_finite()).then_some(Rect {
        x: left,
        y: top,
        width: right - left,
        height: bottom - top,
    })
}
