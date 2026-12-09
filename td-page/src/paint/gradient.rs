//! A box's gradient backgrounds (CSS Images 3 §3), painted within its
//! padding edge as opaque fills over its background colour, every layer
//! laid over those below it, the last listed lowest. A gradient's colour
//! is found along its line (or ray) at `t`; the colours between two
//! stops are stepped in levels of at most `STEP` in any channel, so a
//! run of pixels in one level of every layer is one fill, its ends found
//! where each layer's `t` crosses its level's.

use super::rounded::{span, Edges, Radii, Runs};
use super::{Ground, Painter, Rect};
use td_css::values::{
    Direction, Extent, Images, Layer, Offset, Shape, Stop, MAX_LAYERS, MAX_STOPS,
};
use td_math::f64 as math;

/// The most a level steps any channel: two of 255, which no eye tells
/// apart side by side.
const STEP: f64 = 2.0;

/// The fills a box's gradients aim at, past which rows are taken a few
/// at a time: an angled gradient's level boundaries step that many rows.
const AIM: i64 = 4_096;

/// The most fills a box's gradients make: past it a row's runs are made
/// at least as wide as hold it, each the colour at its middle.
pub(super) const MOST_FILLS: i64 = 4 * AIM;

/// The most rows taken at a time.
const MOST_ROWS: i64 = 16;

/// A repeating gradient whose stops repeat within this many device
/// pixels is painted its mean colour, as a pixel would average it.
const FINEST: f64 = 2.0;

/// The area a box's backgrounds lie in: its padding edge in device
/// pixels and that edge's radii, and the device pixels a CSS px spans.
pub(super) struct Area {
    pub edges: Edges,
    pub radii: Radii,
    pub scale: f64,
}

/// `offset` in device pixels against `basis`, its px `scale` each.
fn resolve(offset: Offset, basis: f64, scale: f64) -> f64 {
    Offset {
        px: offset.px * scale,
        percent: offset.percent,
    }
    .resolve(basis)
}

/// Whether `images` lists a gradient: a list of URLs and `none` alone
/// paints as `none` does, making nothing.
pub(crate) fn any(images: &Images) -> bool {
    images
        .layers()
        .iter()
        .any(|layer| matches!(layer, Layer::Gradient { .. }))
}

/// The work making `images`' layers costs: a unit a layer and a stop.
pub(super) fn cost(images: &Images) -> usize {
    images
        .layers()
        .iter()
        .map(|layer| 1 + images.stops(layer).len())
        .sum()
}

/// A colour premultiplied, each channel 0 to 255.
type Premultiplied = [f64; 4];

fn premultiply(c: td_css::values::Color) -> Premultiplied {
    let alpha = f64::from(c.alpha);
    [
        f64::from(c.red) * alpha / 255.0,
        f64::from(c.green) * alpha / 255.0,
        f64::from(c.blue) * alpha / 255.0,
        alpha,
    ]
}

/// `top` laid over `under`.
fn over(top: Premultiplied, under: Premultiplied) -> Premultiplied {
    let keep = 1.0 - top[3] / 255.0;
    let [r, g, b, a] = top;
    let [ur, ug, ub, ua] = under;
    [r + ur * keep, g + ug * keep, b + ub * keep, a + ua * keep]
}

/// A premultiplied colour as it shows on `ground`.
fn shown(ground: &Ground, c: Premultiplied) -> Option<u32> {
    let [r, g, b, a] = c;
    ground.shows([r, g, b], a / 255.0)
}

/// A gradient's stops placed along its line, as CSS Images 4's colour
/// stop fixup places them: each a position in line lengths and a colour,
/// and between each two the hint's share of the way, if any.
struct Ramp {
    at: [f64; MAX_STOPS],
    colours: [Premultiplied; MAX_STOPS],
    hints: [Option<f64>; MAX_STOPS],
    /// Levels each segment is stepped in.
    levels: [u32; MAX_STOPS],
    len: usize,
    repeating: bool,
}

impl Ramp {
    /// `stops` placed along a line `length` device pixels long, their px
    /// `scale` device pixels each; none
    /// with fewer than two colours.
    fn new(stops: &[Stop], length: f64, scale: f64, repeating: bool) -> Option<Self> {
        let mut ramp = Self {
            at: [f64::NAN; MAX_STOPS],
            colours: [[0.0; 4]; MAX_STOPS],
            hints: [None; MAX_STOPS],
            levels: [1; MAX_STOPS],
            len: 0,
            repeating,
        };
        let length = length.max(f64::MIN_POSITIVE);
        // Stops and hints alike go no further back than any before them;
        // the first colour stop is at 0 where it has no position.
        let mut most = f64::NEG_INFINITY;
        let mut pending_hint = None;
        for stop in stops {
            let placed = stop.position.map(|o| {
                let at = (resolve(o, length, scale) / length).max(most);
                most = at;
                at
            });
            match stop.color {
                None => pending_hint = placed,
                Some(colour) => {
                    let at = ramp.len;
                    let position = match (placed, at) {
                        (Some(position), _) => position,
                        (None, 0) => {
                            most = most.max(0.0);
                            0.0
                        }
                        (None, _) => f64::NAN,
                    };
                    *ramp.at.get_mut(at)? = position;
                    *ramp.colours.get_mut(at)? = premultiply(colour);
                    if let Some(previous) = at.checked_sub(1) {
                        *ramp.hints.get_mut(previous)? = pending_hint.take();
                    }
                    ramp.len += 1;
                }
            }
        }
        if ramp.len < 2 {
            return None;
        }
        let last = ramp.len - 1;
        let at = ramp.at.get_mut(..ramp.len)?;
        // The last colour stop is at 100% where it has none, but not
        // before one before it.
        if at.get(last).is_some_and(|a| a.is_nan()) {
            *at.get_mut(last)? = most.max(1.0);
        }
        // Those without a position spread evenly between those with.
        let mut i = 0;
        while i < ramp.len {
            if at.get(i).is_some_and(|a| a.is_nan()) {
                let before = i.checked_sub(1).and_then(|b| at.get(b)).copied()?;
                let mut end = i;
                while at.get(end).is_some_and(|a| a.is_nan()) {
                    end += 1;
                }
                let after = at.get(end).copied()?;
                let gaps = (end - i + 1) as f64;
                for (k, slot) in at.get_mut(i..end)?.iter_mut().enumerate() {
                    *slot = before + (after - before) * (k + 1) as f64 / gaps;
                }
                i = end;
            }
            i += 1;
        }
        // A hint lies between its two stops, as a share of the way.
        for s in 0..last {
            let (Some(&from), Some(&to)) = (at.get(s), at.get(s + 1)) else {
                break;
            };
            if let Some(hint) = ramp.hints.get_mut(s) {
                *hint = hint.map(|h| {
                    if to > from {
                        ((h.clamp(from, to) - from) / (to - from)).clamp(0.0, 1.0)
                    } else {
                        0.5
                    }
                });
            }
            let (Some(a), Some(b)) = (ramp.colours.get(s), ramp.colours.get(s + 1)) else {
                break;
            };
            let most = a
                .iter()
                .zip(b.iter())
                .map(|(a, b)| (a - b).abs())
                .fold(0.0, f64::max);
            if let Some(levels) = ramp.levels.get_mut(s) {
                *levels = (math::ceil(most / STEP) as u32).clamp(1, 128);
            }
        }
        Some(ramp)
    }
    /// Its mean colour over a repeat: each segment's mean by its length;
    /// with no length to repeat over, its colours' mean, as CSS Images 4
    /// paints a repeating gradient of no period.
    fn mean(&self) -> Premultiplied {
        let colours = self.colours.get(..self.len).unwrap_or(&[]);
        let period = self.last() - self.first();
        let mut sum = [0.0; 4];
        if period <= 1e-9 {
            for c in colours {
                for (s, c) in sum.iter_mut().zip(c) {
                    *s += c / colours.len().max(1) as f64;
                }
            }
            return sum;
        }
        for (i, pair) in colours.windows(2).enumerate() {
            let (Some(&from), Some(&to)) = (self.at.get(i), self.at.get(i + 1)) else {
                break;
            };
            let share = (to - from) / period;
            if let [a, b] = pair {
                for ((s, a), b) in sum.iter_mut().zip(a).zip(b) {
                    *s += (a + b) / 2.0 * share;
                }
            }
        }
        sum
    }
    fn first(&self) -> f64 {
        self.at.first().copied().unwrap_or(0.0)
    }
    fn last(&self) -> f64 {
        self.len
            .checked_sub(1)
            .and_then(|l| self.at.get(l))
            .copied()
            .unwrap_or(1.0)
    }
    /// The level `t` lies in: its colour and the span of `t` it holds.
    fn level(&self, t: f64) -> (Premultiplied, f64, f64) {
        let (first, last) = (self.first(), self.last());
        let period = last - first;
        let (t, shift) = if self.repeating && period > 1e-9 {
            let turns = math::floor((t - first) / period);
            (t - turns * period, turns * period)
        } else {
            (t, 0.0)
        };
        let colour = |i: usize| self.colours.get(i).copied().unwrap_or([0.0; 4]);
        if t < first {
            return (colour(0), f64::NEG_INFINITY, first + shift);
        }
        if t >= last {
            let end = if self.repeating && period > 1e-9 {
                last + shift
            } else {
                f64::INFINITY
            };
            return (colour(self.len.saturating_sub(1)), last + shift, end);
        }
        // The last segment starting at or before `t`, found by halves of
        // the positions, which never fall: at a position two stops
        // share, the later one's colour holds from it on.
        let starts = self.at.get(..self.len.saturating_sub(1)).unwrap_or(&[]);
        let s = starts.partition_point(|&a| a <= t).saturating_sub(1);
        let (from, to) = (
            self.at.get(s).copied().unwrap_or(0.0),
            self.at.get(s + 1).copied().unwrap_or(1.0),
        );
        if to <= from {
            return (colour(s + 1), from + shift, to + shift);
        }
        let levels = f64::from(self.levels.get(s).copied().unwrap_or(1));
        let share = (t - from) / (to - from);
        let step = math::floor(share * levels).min(levels - 1.0);
        let lo = from + (to - from) * step / levels;
        let hi = from + (to - from) * (step + 1.0) / levels;
        let mut middle = (step + 0.5) / levels;
        if let Some(Some(hint)) = self.hints.get(s) {
            middle = if *hint <= 0.0 {
                1.0
            } else if *hint >= 1.0 {
                0.0
            } else {
                math::pow(middle, -core::f64::consts::LN_2 / math::ln(*hint))
            };
        }
        let (a, b) = (colour(s), colour(s + 1));
        let mut mixed = [0.0; 4];
        for ((out, a), b) in mixed.iter_mut().zip(a).zip(b) {
            *out = a + (b - a) * middle;
        }
        (mixed, lo + shift, hi + shift)
    }
}

/// Where along its line or ray a gradient lies at a point.
enum Geometry {
    /// `t` = `origin` + `across` x + `down` y.
    Linear { origin: f64, across: f64, down: f64 },
    /// `t` = sqrt(((x - cx) / rx)^2 + ((y - cy) / ry)^2).
    Radial { cx: f64, cy: f64, rx: f64, ry: f64 },
}

/// A layer's line, or its ray, over the padding box `edges`, and the
/// length its stops are placed along, its px `scale` device pixels each.
fn geometry(shape: &Shape, edges: Edges, scale: f64) -> (Geometry, f64) {
    let [l, t, r, b] = edges;
    let (width, height) = (r - l, b - t);
    match *shape {
        Shape::Linear(direction) => {
            let (dx, dy) = match direction {
                Direction::Angle(degrees) => {
                    let radians = degrees.to_radians();
                    // A right angle's other component is none, not a
                    // rounding's trace of it.
                    let snap = |n: f64| if n.abs() < 1e-12 { 0.0 } else { n };
                    let (sin, cos) = math::sin_cos(radians);
                    (snap(sin), snap(-cos))
                }
                // Toward a corner, the line at right angles to the
                // diagonal between the other two.
                Direction::Corner { right, bottom } => {
                    let norm = math::hypot(width, height).max(f64::MIN_POSITIVE);
                    let sx = if right { 1.0 } else { -1.0 };
                    let sy = if bottom { 1.0 } else { -1.0 };
                    (sx * height / norm, sy * width / norm)
                }
            };
            let length = (width * dx).abs() + (height * dy).abs();
            let length = length.max(f64::MIN_POSITIVE);
            let (cx, cy) = (l + width / 2.0, t + height / 2.0);
            // t = ((p - centre) . d) / length + 1/2
            (
                Geometry::Linear {
                    origin: 0.5 - (cx * dx + cy * dy) / length,
                    across: dx / length,
                    down: dy / length,
                },
                length,
            )
        }
        Shape::Radial {
            circle,
            extent,
            x,
            y,
        } => {
            let cx = l + resolve(x, width, scale);
            let cy = t + resolve(y, height, scale);
            let (near_x, far_x) = (
                (cx - l).abs().min((r - cx).abs()),
                (cx - l).abs().max((r - cx).abs()),
            );
            let (near_y, far_y) = (
                (cy - t).abs().min((b - cy).abs()),
                (cy - t).abs().max((b - cy).abs()),
            );
            let (rx, ry) = match (extent, circle) {
                (Extent::Size(a, _), true) => (resolve(a, width, scale), resolve(a, width, scale)),
                (Extent::Size(a, b), false) => {
                    (resolve(a, width, scale), resolve(b, height, scale))
                }
                (Extent::ClosestSide, true) => (near_x.min(near_y), near_x.min(near_y)),
                (Extent::FarthestSide, true) => (far_x.max(far_y), far_x.max(far_y)),
                (Extent::ClosestCorner, true) => {
                    let radius = math::hypot(near_x, near_y);
                    (radius, radius)
                }
                (Extent::FarthestCorner, true) => {
                    let radius = math::hypot(far_x, far_y);
                    (radius, radius)
                }
                (Extent::ClosestSide, false) => (near_x, near_y),
                (Extent::FarthestSide, false) => (far_x, far_y),
                (Extent::ClosestCorner, false) => (
                    near_x * core::f64::consts::SQRT_2,
                    near_y * core::f64::consts::SQRT_2,
                ),
                (Extent::FarthestCorner, false) => (
                    far_x * core::f64::consts::SQRT_2,
                    far_y * core::f64::consts::SQRT_2,
                ),
            };
            let (rx, ry) = (rx.max(1e-6), ry.max(1e-6));
            (Geometry::Radial { cx, cy, rx, ry }, rx)
        }
    }
}

/// The pixel `x` runs to, from `x`, in the level `t` holds at `x`'s
/// centre along row `y`: at least one pixel, at most to `end`.
fn run(ramp: &Ramp, geometry: &Geometry, x: i64, y: f64, end: i64) -> (i64, Premultiplied) {
    let centre = x as f64 + 0.5;
    let finish = |boundary: f64| {
        if boundary.is_finite() {
            (boundary.clamp(i64::MIN as f64 / 4.0, i64::MAX as f64 / 4.0) as i64)
                .max(x + 1)
                .min(end)
        } else {
            end
        }
    };
    match *geometry {
        Geometry::Linear {
            origin,
            across,
            down,
        } => {
            let t = origin + across * centre + down * y;
            let (colour, lo, hi) = ramp.level(t);
            // Pixels whose centres stay within the level: t rises with x
            // toward `hi`, or falls toward `lo`.
            let to = if across > 0.0 {
                finish(math::ceil((hi - origin - down * y) / across - 0.5))
            } else if across < 0.0 {
                finish(math::floor((lo - origin - down * y) / across - 0.5) + 1.0)
            } else {
                end
            };
            (to, colour)
        }
        Geometry::Radial { cx, cy, rx, ry } => {
            let dy = (y - cy) / ry;
            let dx = (centre - cx) / rx;
            let q = dy * dy;
            let t = math::sqrt(dx * dx + q);
            let (colour, lo, hi) = ramp.level(t);
            let reach = |level: f64| rx * math::sqrt((level * level - q).max(0.0));
            let to = if centre < cx {
                // Falling toward the centre: within while t >= lo, up to
                // the centre's pixel.
                let middle = math::ceil(cx - 0.5);
                let edge = if lo.is_finite() && lo * lo > q {
                    math::floor(cx - reach(lo) - 0.5) + 1.0
                } else {
                    middle
                };
                finish(edge.min(middle))
            } else {
                finish(math::ceil(cx + reach(hi) - 0.5))
            };
            (to, colour)
        }
    }
}

/// A gradient layer ready to paint: its stops along its line or ray, and
/// the line; or one colour where it repeats finer than a pixel.
struct Paint {
    ramp: Ramp,
    geometry: Geometry,
    uniform: Option<Premultiplied>,
}

/// A gradient layer of `images` over the padding box `edges`, its px
/// `scale` device pixels each; none for another or one of no colours.
fn layer_paint(images: &Images, layer: &Layer, edges: Edges, scale: f64) -> Option<Paint> {
    let Layer::Gradient {
        shape, repeating, ..
    } = layer
    else {
        return None;
    };
    let (geometry, length) = geometry(shape, edges, scale);
    let ramp = Ramp::new(images.stops(layer), length, scale, *repeating)?;
    let fine = *repeating && (ramp.last() - ramp.first()) * length <= FINEST + 1e-9;
    let uniform = fine.then(|| ramp.mean());
    Some(Paint {
        ramp,
        geometry,
        uniform,
    })
}

/// `images`' gradient layers over `area`, bottom first, into `out`; how
/// many.
fn layers(images: &Images, area: &Area, out: &mut [Option<Paint>; MAX_LAYERS]) -> usize {
    let mut count = 0usize;
    for layer in images.layers().iter().rev() {
        let Some(paint) = layer_paint(images, layer, area.edges, area.scale) else {
            continue;
        };
        let Some(slot) = out.get_mut(count) else {
            break;
        };
        *slot = Some(paint);
        count += 1;
    }
    count
}

/// A layer's colour at pixel `x` of row `y`, and the pixel its run in one
/// level reaches, at most `end`.
fn layer_at(paint: &Paint, x: i64, y: f64, end: i64) -> (i64, Premultiplied) {
    match paint.uniform {
        Some(uniform) => (end, uniform),
        None => run(&paint.ramp, &paint.geometry, x, y, end),
    }
}

/// From pixel `x` of row `y`, the pixel the run in one level of every
/// layer reaches, at most `end`, and their colour laid bottom up.
fn composite(paints: &[Option<Paint>], x: i64, y: f64, end: i64) -> (i64, Premultiplied) {
    let mut colour = [0.0; 4];
    let mut to = end;
    for paint in paints.iter().flatten() {
        let (reach, layer) = layer_at(paint, x, y, end);
        to = to.min(reach);
        colour = over(layer, colour);
    }
    (to.max(x + 1), colour)
}

/// The colour `images`' gradients lay at the middle of the padding box
/// `edges`, in device pixels at `scale` a CSS px: a box's ground for what
/// is drawn on it; none without a gradient. Each layer is made and read
/// in turn, none held.
pub(super) fn middle(images: &Images, edges: Edges, scale: f64) -> Option<Premultiplied> {
    let [l, t, r, b] = edges;
    let x = math::floor((l + r) / 2.0) as i64;
    let mut colour = None;
    for layer in images.layers().iter().rev() {
        if let Some(paint) = layer_paint(images, layer, edges, scale) {
            let (_, layer) = layer_at(&paint, x, (t + b) / 2.0, x + 1);
            colour = Some(over(layer, colour.unwrap_or([0.0; 4])));
        }
    }
    colour
}

/// Paints `images`' gradient layers within `area`, each laid over those
/// below it, the last lowest, on `ground` within `clip`.
pub(super) fn paint(p: &mut Painter, images: &Images, area: &Area, ground: Ground, clip: Rect) {
    let Some(clip) = clip.intersection(p.damage) else {
        return;
    };
    // Nothing is made where no gradient lies or none of the area shows.
    let [l, t, r, b] = area.edges;
    let bottom = clip.y.saturating_add(i64::from(clip.height));
    let right = clip.x.saturating_add(i64::from(clip.width));
    let shows = (math::floor(t) as i64) < bottom
        && (math::ceil(b) as i64) > clip.y
        && (math::floor(l) as i64) < right
        && (math::ceil(r) as i64) > clip.x
        && r > l
        && b > t;
    let gradients = images
        .layers()
        .iter()
        .any(|layer| matches!(layer, Layer::Gradient { .. }));
    if !shows || !gradients {
        return;
    }
    let mut slots: [Option<Paint>; MAX_LAYERS] = [const { None }; MAX_LAYERS];
    // Making the layers costs their stops.
    if !p.work(cost(images)) {
        return;
    }
    let count = layers(images, area, &mut slots);
    let paints = slots.get(..count).unwrap_or(&[]);
    if !paints.is_empty() {
        rows(p, paints, area, ground, clip);
    }
}

/// How many fills a row of `geometry` makes across `width` pixels, at
/// most: the levels its `t` crosses there.
fn runs_across(ramp: &Ramp, geometry: &Geometry, width: f64) -> i64 {
    let spread = match *geometry {
        Geometry::Linear { across, .. } => (across * width).abs(),
        Geometry::Radial { rx, .. } => 2.0 * width / rx,
    };
    let span = (ramp.last() - ramp.first()).max(1e-9);
    let levels: u32 = ramp.levels.iter().take(ramp.len.saturating_sub(1)).sum();
    let crossed = spread / span * f64::from(levels.max(1)) + 2.0;
    (crossed.min(width + 1.0).max(1.0)) as i64
}

fn rows(p: &mut Painter, paints: &[Option<Paint>], area: &Area, ground: Ground, clip: Rect) {
    let [l, t, r, b] = area.edges;
    let first = (math::floor(t) as i64).max(clip.y);
    let last = (math::ceil(b) as i64).min(clip.y.saturating_add(i64::from(clip.height)));
    let from = (math::floor(l) as i64).max(clip.x);
    let to = (math::ceil(r) as i64).min(clip.x.saturating_add(i64::from(clip.width)));
    if first >= last || from >= to {
        return;
    }
    // Whether every layer is one colour or changes along x alone, or
    // along y alone.
    let along = |x_alone: bool| {
        paints.iter().flatten().all(|paint| match paint.geometry {
            _ if paint.uniform.is_some() => true,
            Geometry::Linear { across, down, .. } => {
                if x_alone {
                    down == 0.0
                } else {
                    across == 0.0
                }
            }
            Geometry::Radial { .. } => false,
        })
    };
    // Rows alike: every layer along x alone, past the area's corners;
    // one colour a row: every layer along y alone.
    let (flat, down) = (along(true), along(false));
    let [tl, tr, br, bl] = area.radii;
    let corner_top = t + tl.1.max(tr.1);
    let corner_bottom = b - bl.1.max(br.1);
    let rows = last - first;
    let width = to - from;
    // Rows whose centres lie between the corners: the rest are taken a
    // row at a time, as the area's edge moves each.
    let middle_from = (math::ceil(corner_top - 0.5) as i64).clamp(first, last);
    let middle_to = (math::ceil(corner_bottom - 0.5) as i64).clamp(middle_from, last);
    let cornered = rows - (middle_to - middle_from);
    let per_row: i64 = paints
        .iter()
        .flatten()
        .filter(|paint| paint.uniform.is_none())
        .map(|paint| runs_across(&paint.ramp, &paint.geometry, width as f64))
        .sum::<i64>()
        .clamp(1, width.max(1));
    let block = (rows.saturating_mul(per_row) / AIM).clamp(1, MOST_ROWS);
    // The rows are made in steps: each corner row, and the middle's in
    // one band where rows are alike, else in blocks; down the box a row
    // each. Each step may make its share of the fills left, and at least
    // one, so a box makes at most MOST_FILLS where it takes no more
    // steps than that.
    let steps = if down {
        rows
    } else if flat {
        cornered + 2
    } else {
        cornered + (middle_to - middle_from + block - 1) / block + 1
    };
    let (mut step, mut made) = (0i64, 0i64);
    // Each layer's colour at a point and the run it holds costs a unit,
    // a radial one's two square roots two.
    let per_point = paints
        .iter()
        .flatten()
        .map(|paint| match paint.geometry {
            _ if paint.uniform.is_some() => 1,
            Geometry::Linear { .. } => 1,
            Geometry::Radial { .. } => 2,
        })
        .sum::<usize>()
        .max(1);
    let mut y = first;
    // One colour a row: rows of one colour one band.
    let mut band: Option<(i64, i64, i64, Option<u32>)> = None;
    while y < last {
        // A step and its span across.
        if p.cut || !p.work(2) {
            return;
        }
        let allowed = ((MOST_FILLS - made).max(0) / (steps - step).max(1)).max(1);
        step += 1;
        let centre = y as f64 + 0.5;
        let between = centre >= corner_top && centre < corner_bottom;
        let height = if flat && between {
            ((math::floor(corner_bottom) as i64).min(last) - y).max(1)
        } else if flat || down || !between {
            1
        } else {
            block.min(last - y).min(middle_to - y).max(1)
        };
        let sample = y as f64 + height as f64 / 2.0;
        let (start, stop) = match span(area.edges, area.radii, sample) {
            Some((sl, sr)) => (
                (math::ceil(sl - 0.5) as i64).max(from),
                (math::ceil(sr - 0.5) as i64).min(to),
            ),
            None => (to, to),
        };
        if down && start < stop {
            if !p.work(per_point) {
                return flush_band(p, band, y, clip);
            }
            let (_, colour) = composite(paints, start, sample, stop);
            let colour = shown(&ground, colour);
            match band {
                Some((by, bx, bend, c)) if bx == start && bend == stop && c == colour => {
                    band = Some((by, bx, bend, c));
                }
                _ => {
                    flush_band(p, band, y, clip);
                    band = Some((y, start, stop, colour));
                    made += 1;
                }
            }
            y += height;
            continue;
        }
        flush_band(p, band.take(), y, clip);
        let mut runs = Runs {
            y,
            height: u32::try_from(height).unwrap_or(1),
            clip,
            open: None,
        };
        // Past its share of the fills, a run is at least `widest` wide.
        let widest = ((stop - start).max(0) + allowed - 1) / allowed;
        let mut x = start;
        while x < stop {
            if !p.work(per_point) {
                return runs.flush(p);
            }
            let (end, colour) = composite(paints, x, sample, stop);
            let (end, colour) = if end - x < widest {
                // Too fine to fill each level: the colour at the run's
                // middle.
                if !p.work(per_point) {
                    return runs.flush(p);
                }
                let end = (x + widest).min(stop);
                (end, composite(paints, (x + end - 1) / 2, sample, stop).1)
            } else {
                (end, colour)
            };
            runs.add(p, x, end, shown(&ground, colour));
            made += 1;
            x = end;
        }
        runs.flush(p);
        y += height;
    }
    flush_band(p, band, last, clip);
}

/// A band of rows of one colour from its first row to `end`.
fn flush_band(p: &mut Painter, band: Option<(i64, i64, i64, Option<u32>)>, end: i64, clip: Rect) {
    let Some((y, from, to, Some(colour))) = band else {
        return;
    };
    let (Ok(width), Ok(height)) = (u32::try_from(to - from), u32::try_from(end - y)) else {
        return;
    };
    if width == 0 || height == 0 {
        return;
    }
    let colour = p.colour(colour);
    p.fill(
        Rect {
            x: from,
            y,
            width,
            height,
        },
        colour,
        clip,
    );
}
