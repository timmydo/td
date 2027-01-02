//! A box's outer shadows (Backgrounds 3 §7.1), painted beneath its
//! background as opaque fills: at each point every shadow's colour at the
//! share its blur leaves of it, laid one over another from the last
//! listed up, composed through the box's ground. A shadow is the box's
//! border edge offset and spread with its corners, blurred by a Gaussian
//! of half the blur radius: exactly, as erf across each axis, for a
//! square box, and integrated down the rows for a rounded one. Nothing is
//! drawn within the box's own border edge.

use super::rounded::{span, Edges, Radii, Runs};
use super::{Ground, Painter, Rect};
use td_css::values::Shadow;
use td_math::f64 as math;

/// The Gaussian's reach in deviations: past it a shadow is taken as
/// none, and within its shape so far in as whole (0.13% either way).
const REACH: f64 = 3.0;

/// The most device pixels a blur's falloff is sampled apart, each way: a
/// cell of a quarter deviation, which moves the share at most 10% of
/// the way to its next sample.
const MOST_CELL: i64 = 8;

/// Rows a rounded shadow's share is integrated over at a point, within
/// three deviations of it.
const ROWS: usize = 16;

/// Work units a share costs, each about an erf's or a span's time: a
/// rectangle's four erf, a rounded corner's five a row it integrates
/// (a span and four erf), a hard shadow's span a sampled row.
const PRODUCT_COST: usize = 4;
const ROW_COST: usize = 5;
const HARD_ROWS: usize = 16;

/// Cache the first four blurred corners on each row. Additional ones keep the
/// point-by-point path so stack space stays independent of MAX_SHADOWS.
const CACHED: usize = 4;

/// Work units each shadow adds to a row's setup: its band and its
/// reach's and whole part's spans.
const CAST_SETUP: usize = 3;

/// The box a shadow is cast by: its border edge, in device pixels, and
/// its corners' radii.
pub(super) struct Caster {
    pub outer: Edges,
    pub radii: Radii,
}

/// `erfc` (Abramowitz and Stegun 7.1.26, within 1.5e-7): std has none.
fn erfc(x: f64) -> f64 {
    let z = x.abs();
    let t = 1.0 / (1.0 + 0.327_591_1 * z);
    let poly = t
        * (0.254_829_592
            + t * (-0.284_496_736
                + t * (1.421_413_741 + t * (-1.453_152_027 + t * 1.061_405_429))));
    let tail = poly * math::exp(-z * z);
    if x >= 0.0 {
        tail
    } else {
        2.0 - tail
    }
}

fn erf(x: f64) -> f64 {
    1.0 - erfc(x)
}

/// A spread corner's radius (Backgrounds 3 §7.1): grown by the spread,
/// less where the radius is smaller than it, so a square corner stays
/// square; shrunk by a negative spread, not past none.
fn spread_radius(radius: f64, spread: f64) -> f64 {
    if radius <= 0.0 {
        return 0.0;
    }
    if spread > 0.0 && radius < spread {
        let ratio = radius / spread - 1.0;
        return radius + spread * (1.0 + ratio * ratio * ratio);
    }
    (radius + spread).max(0.0)
}

/// One shadow's shape, its blur, and its colour, premultiplied.
struct Cast {
    shape: Edges,
    radii: Radii,
    /// Half the blur radius, in device pixels.
    sigma: f64,
    /// How far past and within the shape the falloff reaches.
    reach: f64,
    colour: [f64; 3],
    alpha: f64,
}

impl Cast {
    /// Whether the share at height `y` is integrated down the rows: a
    /// blurred shadow with a rounded corner within reach.
    fn integrated(&self, y: f64) -> bool {
        let [_, t, _, b] = self.shape;
        let (from, to) = ((y - self.reach).max(t), (y + self.reach).min(b));
        let [tl, tr, br, bl] = self.radii;
        let straight_from = t + tl.1.max(tr.1);
        let straight_to = b - bl.1.max(br.1);
        !(to <= from || (from >= straight_from && to <= straight_to))
    }
    /// A hard shadow cannot cover any part of a pixel outside its box.
    fn misses_pixel(&self, x: f64, y: f64) -> bool {
        let [l, t, r, b] = self.shape;
        self.sigma < 0.5 && (x + 0.5 <= l || x - 0.5 >= r || y + 0.5 <= t || y - 0.5 >= b)
    }

    /// What the share at height `y` costs, in work units.
    fn cost(&self, y: f64) -> usize {
        if self.sigma < 0.5 {
            HARD_ROWS
        } else if self.integrated(y) {
            ROWS * ROW_COST
        } else {
            PRODUCT_COST
        }
    }
    /// The share of the shadow at `(x, y)`: a hard one's coverage of the
    /// pixel centred there, sampled in rows as a rounded box's edge is,
    /// a blurred one's Gaussian of its shape.
    fn share(&self, x: f64, y: f64) -> f64 {
        if self.sigma < 0.5 {
            let mut covered = 0.0;
            for k in 0..HARD_ROWS {
                let row = y - 0.5 + (k as f64 + 0.5) / HARD_ROWS as f64;
                if let Some((l, r)) = span(self.shape, self.radii, row) {
                    covered += (r.min(x + 0.5) - l.max(x - 0.5)).max(0.0);
                }
            }
            return (covered / HARD_ROWS as f64).clamp(0.0, 1.0);
        }
        let s = self.sigma * core::f64::consts::SQRT_2;
        let [l, t, r, b] = self.shape;
        let across = |l: f64, r: f64| 0.5 * (erf((x - l) / s) - erf((x - r) / s));
        // Where the rows within reach of `y` are all straight, the shape
        // is a rectangle there, and the blur of one is the product of
        // each axis's.
        if !self.integrated(y) {
            return across(l, r) * 0.5 * (erf((y - t) / s) - erf((y - b) / s));
        }
        // A corner within reach: each row's extent blurred across, the
        // rows weighed by the Gaussian down, at their midpoints.
        let mut total = 0.0;
        self.weights(y, |sl, sr, weight| total += weight * across(sl, sr));
        total.clamp(0.0, 1.0)
    }

    fn weights(&self, y: f64, mut take: impl FnMut(f64, f64, f64)) {
        let [_, t, _, b] = self.shape;
        let (from, to) = ((y - self.reach).max(t), (y + self.reach).min(b));
        let step = (to - from) / ROWS as f64;
        let s = self.sigma * core::f64::consts::SQRT_2;
        for k in 0..ROWS {
            let row = from + (k as f64 + 0.5) * step;
            let Some((sl, sr)) = span(self.shape, self.radii, row) else {
                continue;
            };
            let weight = 0.5 * (erf((row + step / 2.0 - y) / s) - erf((row - step / 2.0 - y) / s));
            take(sl, sr, weight);
        }
    }
    /// `edges` grown by `by` each way, their radii with them.
    fn grown(edges: Edges, radii: Radii, by: f64) -> (Edges, Radii) {
        let [l, t, r, b] = edges;
        (
            [l - by, t - by, r + by, b + by],
            radii.map(|(x, y)| ((x + by).max(0.0), (y + by).max(0.0))),
        )
    }
}

/// The rows from `y` on alike in a box of `edges` and `radii` grown by
/// `by`: its straight part, or above or below it; None in a corner's.
fn alike_until(edges: Edges, radii: Radii, by: f64, y: f64) -> Option<f64> {
    let [_, t, _, b] = edges;
    let [tl, tr, br, bl] = radii;
    let corner = |a: (f64, f64), b: (f64, f64)| a.0.max(a.1).max(b.0).max(b.1);
    let (top, bottom) = (t - by, b + by);
    let (from, to) = (t + corner(tl, tr) + by, b - corner(bl, br) - by);
    if y < top {
        Some(top)
    } else if y >= bottom {
        Some(f64::INFINITY)
    } else if y >= from && y < to {
        Some(to)
    } else {
        None
    }
}

/// The most shadows one paint composes: td-css's own bound.
const MOST: usize = td_css::values::MAX_SHADOWS;

/// Extents and vertical weights shared by cells at one height.
struct Samples {
    rows: [(f64, f64, f64); ROWS],
    len: usize,
    min_left: f64,
    max_left: f64,
    min_right: f64,
    max_right: f64,
    scale: f64,
}

impl Samples {
    fn new(cast: &Cast, y: f64) -> Self {
        let mut samples = Self {
            rows: [(0.0, 0.0, 0.0); ROWS],
            len: 0,
            min_left: f64::INFINITY,
            max_left: f64::NEG_INFINITY,
            min_right: f64::INFINITY,
            max_right: f64::NEG_INFINITY,
            scale: cast.sigma * core::f64::consts::SQRT_2,
        };
        cast.weights(y, |l, r, weight| {
            if let Some(row) = samples.rows.get_mut(samples.len) {
                *row = (l, r, weight);
                samples.len += 1;
                samples.min_left = samples.min_left.min(l);
                samples.max_left = samples.max_left.max(l);
                samples.min_right = samples.min_right.min(r);
                samples.max_right = samples.max_right.max(r);
            }
        });
        samples
    }

    fn share(&self, x: f64, charge: impl FnOnce(usize) -> bool) -> Option<f64> {
        // At |z| >= 7 the tail is below 1e-21 and erf rounds to +/-1.
        let far = 7.0 * self.scale;
        if self.min_left - x >= far || x - self.max_right >= far {
            return charge(1).then_some(0.0);
        }
        let left = x - self.max_left < far;
        let right = self.min_right - x < far;
        let axes = usize::from(left) + usize::from(right);
        if !charge(1 + ROWS / 4 + axes * self.len) {
            return None;
        }
        let mut total = 0.0;
        for &(l, r, weight) in self.rows.iter().take(self.len) {
            let a = if left { erf((x - l) / self.scale) } else { 1.0 };
            let b = if right {
                erf((x - r) / self.scale)
            } else {
                -1.0
            };
            total += weight * (0.5 * (a - b));
        }
        Some(total.clamp(0.0, 1.0))
    }
}

/// A box's outer shadows ready to paint: each scaled to device pixels,
/// bottom first, over the ground they are composed on.
pub(super) struct Shade {
    casts: [Option<Cast>; MOST],
    count: usize,
    ground: Ground,
    screen: u32,
}

impl Shade {
    /// `caster`'s outer shadows, each scaled `scale` device pixels to a
    /// CSS px, on `ground`; none where none shows, or once their making,
    /// charged first at `CAST_SETUP` a shadow that shows, cuts the paint.
    pub(super) fn of(
        p: &mut Painter,
        shadows: &[Shadow],
        scale: f64,
        caster: &Caster,
        ground: Ground,
    ) -> Option<Self> {
        // Each shadow that shows is made, and its extent found, though
        // none of it meets the clip.
        let shown = shadows
            .iter()
            .filter(|s| !s.inset && s.color.alpha > 0)
            .count();
        if !p.work(CAST_SETUP.saturating_mul(shown)) {
            return None;
        }
        let [l, t, r, b] = caster.outer;
        let mut casts: [Option<Cast>; MOST] = [const { None }; MOST];
        let mut count = 0usize;
        // Bottom first: composed in this order.
        for shadow in shadows.iter().rev() {
            if shadow.inset || shadow.color.alpha == 0 {
                continue;
            }
            let (dx, dy) = (shadow.x * scale, shadow.y * scale);
            let spread = shadow.spread * scale;
            let shape = [
                l + dx - spread,
                t + dy - spread,
                r + dx + spread,
                b + dy + spread,
            ];
            if shape[2] <= shape[0] || shape[3] <= shape[1] {
                continue;
            }
            let radii = caster.radii.map(|(x, y)| {
                if x > 0.0 && y > 0.0 {
                    (spread_radius(x, spread), spread_radius(y, spread))
                } else {
                    (0.0, 0.0)
                }
            });
            let sigma = shadow.blur * scale / 2.0;
            let reach = if sigma < 0.5 { 0.5 } else { REACH * sigma };
            let c = shadow.color;
            let Some(slot) = casts.get_mut(count) else {
                break;
            };
            *slot = Some(Cast {
                shape,
                radii,
                sigma,
                reach,
                colour: [c.red, c.green, c.blue].map(f64::from),
                alpha: f64::from(c.alpha) / 255.0,
            });
            count += 1;
        }
        (count > 0).then(|| Self {
            casts,
            count,
            screen: ground.screen(),
            ground,
        })
    }
    fn casts(&self) -> &[Option<Cast>] {
        self.casts.get(..self.count).unwrap_or(&[])
    }
    /// What shows at device point (`x`, `y`): the shadows composed on the
    /// ground, or the ground.
    pub(super) fn at(&self, x: f64, y: f64) -> u32 {
        composed(self.casts(), &self.ground, self.screen, |cast| {
            Some(cast.share(x, y))
        })
        .unwrap_or(self.screen)
    }
    /// What `at` costs at height `y`, in work units.
    pub(super) fn cost(&self, y: f64) -> usize {
        cost(self.casts(), y)
    }
}

/// Paints `shade` outside `caster`, composed one over another, the last
/// listed lowest, within `clip`. Each row costs its setup and each
/// sampled cell its shares; only the rows within the clip and the damage
/// are visited.
pub(super) fn paint(p: &mut Painter, shade: &Shade, caster: &Caster, clip: Rect) {
    let Some(clip) = clip.intersection(p.damage) else {
        return;
    };
    cast_all(p, shade.casts(), caster, shade.ground, clip);
}

/// What every share at height `y` costs together, in work units.
fn cost(casts: &[Option<Cast>], y: f64) -> usize {
    casts
        .iter()
        .flatten()
        .map(|cast| cast.cost(y))
        .fold(0usize, usize::saturating_add)
}

/// What the shadows show at `(x, y)`, each at its share over those below
/// it; none where they leave the ground as it shows.
fn composed(
    casts: &[Option<Cast>],
    ground: &Ground,
    screen: u32,
    mut sample: impl FnMut(&Cast) -> Option<f64>,
) -> Option<u32> {
    let (mut colour, mut alpha) = ([0.0; 3], 0.0);
    for cast in casts.iter().flatten() {
        let share = sample(cast)? * cast.alpha;
        for (out, c) in colour.iter_mut().zip(cast.colour) {
            *out = c * share + *out * (1.0 - share);
        }
        alpha = share + alpha * (1.0 - share);
    }
    ground.shows(colour, alpha).filter(|&c| c != screen)
}

fn cast_all(p: &mut Painter, casts: &[Option<Cast>], caster: &Caster, ground: Ground, clip: Rect) {
    let screen = ground.screen();
    // Every shadow's extent together, its falloff included.
    let mut extent = [
        f64::INFINITY,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NEG_INFINITY,
    ];
    let mut cell = MOST_CELL;
    for cast in casts.iter().flatten() {
        let ([l, t, r, b], _) = Cast::grown(cast.shape, cast.radii, cast.reach);
        let [el, et, er, eb] = extent;
        extent = [el.min(l), et.min(t), er.max(r), eb.max(b)];
        cell = cell.min((math::floor(cast.sigma / 4.0) as i64).max(1));
    }
    let [el, et, er, eb] = extent;
    let first = (math::floor(et) as i64).max(clip.y);
    let last = (math::ceil(eb) as i64).min(clip.y.saturating_add(i64::from(clip.height)));
    let from = (math::floor(el) as i64).max(clip.x);
    let to = (math::ceil(er) as i64).min(clip.x.saturating_add(i64::from(clip.width)));
    // A row's setup: the box's span and band, and each shadow's band and
    // its two spans.
    let setup = 2 + CAST_SETUP * casts.len();
    let mut y = first;
    while y < last {
        if p.cut || !p.work(setup) {
            return;
        }
        let at = y as f64 + 0.5;
        // Rows alike in every shadow's straight part and the box's are
        // one band; in the box's corners a row at a time, as its edge
        // moves each; else a cell of rows.
        let boxed = alike_until(caster.outer, caster.radii, 0.0, at);
        let mut alike = boxed;
        for cast in casts.iter().flatten() {
            let end = alike_until(cast.shape, cast.radii, cast.reach, at);
            alike = alike.zip(end).map(|(a, b)| a.min(b));
        }
        // A cell of rows stops at the box's top or bottom, where what it
        // leaves out changes.
        let box_end = boxed
            .filter(|end| end.is_finite())
            .map_or(i64::MAX, |end| (math::ceil(end) as i64 - y).max(1));
        let height = match (alike, boxed) {
            (Some(end), _) if end > at => ((math::floor(end) as i64).min(last) - y).max(1),
            (_, None) => 1,
            _ => cell.min(last - y).min(box_end),
        };
        let sample = if alike.is_some() || height == 1 {
            at
        } else {
            y as f64 + height as f64 / 2.0
        };
        let mut runs = Runs {
            y,
            height: u32::try_from(height).unwrap_or(1),
            clip,
            open: None,
        };
        // Where the row parts: the box's edges, and each shadow's reach
        // and its whole part's.
        let mut cuts = [0i64; 4 * MOST + 2];
        let mut n = 0usize;
        let mut cut = |x: i64| {
            if let Some(slot) = cuts.get_mut(n) {
                *slot = x;
                n += 1;
            }
        };
        let pixel = |e: f64| math::ceil(e - 0.5) as i64;
        let boxed = span(caster.outer, caster.radii, sample).map(|(l, r)| (pixel(l), pixel(r)));
        if let Some((l, r)) = boxed {
            cut(l);
            cut(r);
        }
        // Each shadow's reach and whole part across the row, kept to tell
        // a falloff from none and the whole between the cuts.
        let mut parts = [(None, None); MOST];
        for (cast, part) in casts.iter().flatten().zip(parts.iter_mut()) {
            let (outer, outer_radii) = Cast::grown(cast.shape, cast.radii, cast.reach);
            let (inner, inner_radii) = Cast::grown(cast.shape, cast.radii, -cast.reach);
            *part = (
                span(outer, outer_radii, sample),
                span(inner, inner_radii, sample),
            );
            for (l, r) in [part.0, part.1].into_iter().flatten() {
                cut(math::floor(l) as i64);
                cut(math::ceil(r) as i64);
            }
        }
        let parts = parts.get(..casts.len()).unwrap_or(&[]);
        let mut cache = [const { None }; CACHED];
        let cuts = cuts.get_mut(..n).unwrap_or(&mut []);
        // Sorting the cuts, a unit each.
        if !p.work(cuts.len()) {
            return;
        }
        cuts.sort_unstable();
        let mut x = from;
        let mut next = cuts.iter().copied().filter(|&c| c > from).peekable();
        while x < to {
            while next.peek().is_some_and(|&c| c <= x) {
                next.next();
            }
            let end = next.peek().copied().unwrap_or(to).min(to);
            if let Some((_, br)) = boxed.filter(|&(bl, br)| x >= bl && x < br) {
                runs.add(p, x, br.min(to), None);
                x = br.min(to);
                continue;
            }
            // Between two cuts each shadow is none, whole or falling off
            // throughout: none falling off, one colour.
            let middle = (x as f64 + end as f64) / 2.0;
            let within =
                |part: Option<(f64, f64)>| part.is_some_and(|(l, r)| middle >= l && middle < r);
            let falling = parts
                .iter()
                .any(|&(reach, whole)| within(reach) && !within(whole));
            let stop = if falling { (x + cell).min(end) } else { end };
            let centre = (x as f64 + stop as f64) / 2.0;
            let mut slots = cache.iter_mut();
            let colour = composed(casts, &ground, screen, |cast| {
                if cast.misses_pixel(centre, sample) {
                    return p.work(1).then_some(0.0);
                }
                let cached = if cast.sigma >= 0.5 && cast.integrated(sample) {
                    slots.next()
                } else {
                    None
                };
                if let Some(slot) = cached {
                    if slot.is_none() && !p.work(3 * ROWS) {
                        return None;
                    }
                    return slot
                        .get_or_insert_with(|| Samples::new(cast, sample))
                        .share(centre, |cost| p.work(cost));
                }
                p.work(cast.cost(sample))
                    .then(|| cast.share(centre, sample))
            });
            if p.cut {
                return runs.flush(p);
            }
            runs.add(p, x, stop, colour);
            x = stop;
        }
        runs.flush(p);
        y = y.saturating_add(height.max(1));
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    #[test]
    fn erfc_is_within_its_bound() {
        for (x, want) in [
            (0.0, 1.0),
            (0.5, 0.479_500_122),
            (1.0, 0.157_299_207),
            (2.0, 0.004_677_735),
            (-1.0, 1.842_700_793),
        ] {
            assert!((erfc(x) - want).abs() < 2e-7, "{x}");
        }
    }

    #[test]
    fn a_hard_share_is_the_pixels_coverage_of_its_corners() {
        // A 200 by 40 pill: elliptical corners of 100 by 20.
        let pill = Cast {
            shape: [0.0, 0.0, 200.0, 40.0],
            radii: [(100.0, 20.0); 4],
            sigma: 0.0,
            reach: 0.5,
            colour: [0.0; 3],
            alpha: 1.0,
        };
        assert_eq!(pill.share(100.5, 20.5), 1.0);
        // Beside its end, at mid height, the ellipse reaches its side;
        // near its top left, an ellipse leaves out what a circle of the
        // radii's mean, 60, would hold.
        assert!(pill.share(0.5, 20.5) > 0.4);
        assert_eq!(pill.share(10.5, 2.5), 0.0);
        assert_eq!(pill.share(-0.5, 20.5), 0.0);
        let edge = pill.share(100.5, 0.0);
        assert!(edge > 0.4 && edge < 0.6, "{edge}");
    }

    #[test]
    fn a_hard_shadow_rejects_only_pixels_clear_of_its_box() {
        let cast = Cast {
            shape: [1.25, 2.25, 25.75, 20.75],
            radii: [(4.0, 5.0); 4],
            sigma: 0.25,
            reach: 0.5,
            colour: [0.0; 3],
            alpha: 1.0,
        };
        for (x, y, dx, dy) in [
            (0.75, 10.0, 0.25, 0.0),
            (26.25, 10.0, -0.25, 0.0),
            (10.0, 1.75, 0.0, 0.25),
            (10.0, 21.25, 0.0, -0.25),
        ] {
            assert!(cast.misses_pixel(x, y));
            assert_eq!(cast.share(x, y), 0.0);
            assert!(!cast.misses_pixel(x + dx, y + dy));
            assert_eq!(cast.share(x + dx, y + dy), 0.25);
            let soft = Cast {
                sigma: 0.5,
                reach: REACH * 0.5,
                ..cast
            };
            assert!(!soft.misses_pixel(x, y));
            assert!(soft.share(x, y) > 0.0);
        }
    }

    #[test]
    fn cached_rows_match_point_samples_at_both_edges_and_between() {
        for sigma in [0.5, 3.0, 9.0, 50.0] {
            let cast = Cast {
                shape: [0.25, 2.0, 211.5, 109.0],
                radii: [(40.0, 13.0), (9.0, 24.0), (0.0, 0.0), (22.0, 20.0)],
                sigma,
                reach: REACH * sigma,
                colour: [0.0; 3],
                alpha: 1.0,
            };
            for y in [1.5, 7.0, 18.25, 93.0, 108.0, 110.25] {
                assert!(cast.integrated(y));
                let samples = Samples::new(&cast, y);
                assert_eq!(samples.share(10.5, |_| false), None);
                for col in -50..260 {
                    let x = f64::from(col) + 0.5;
                    assert_eq!(samples.share(x, |_| true), Some(cast.share(x, y)));
                }
            }
        }
    }

    #[test]
    fn cached_rows_charge_for_each_active_end() {
        let cast = Cast {
            shape: [0.0, 0.0, 200.0, 50.0],
            radii: [(12.0, 12.0); 4],
            sigma: 6.0,
            reach: 18.0,
            colour: [0.0; 3],
            alpha: 1.0,
        };
        let samples = Samples::new(&cast, 3.0);
        for x in [-70.0, 270.0] {
            assert_eq!(samples.share(x, |cost| cost == 1), Some(cast.share(x, 3.0)));
            assert_eq!(samples.share(x, |_| false), None);
        }
        for (x, axes) in [(3.5, 1), (100.0, 0), (203.5, 1)] {
            assert!(samples
                .share(x, |cost| cost == 1 + ROWS / 4 + axes * ROWS)
                .is_some());
        }
        let wide = Cast {
            sigma: 24.0,
            reach: 72.0,
            ..cast
        };
        let samples = Samples::new(&wide, 3.0);
        assert!(samples
            .share(100.0, |cost| cost == 1 + ROWS / 4 + 2 * ROWS)
            .is_some());
    }

    /// A share costs what its arithmetic does: a rectangle's product, a
    /// rounded corner's rows, a hard shadow's sampled rows.
    #[test]
    fn a_share_costs_its_rows() {
        let cast = |radii, sigma| Cast {
            shape: [0.0, 0.0, 100.0, 100.0],
            radii,
            sigma,
            reach: REACH * sigma,
            colour: [0.0; 3],
            alpha: 1.0,
        };
        let square = cast([(0.0, 0.0); 4], 4.0);
        let round = cast([(20.0, 20.0); 4], 4.0);
        let hard = cast([(20.0, 20.0); 4], 0.0);
        assert_eq!(square.cost(0.0), PRODUCT_COST);
        assert_eq!(round.cost(0.0), ROWS * ROW_COST);
        assert_eq!(round.cost(50.0), PRODUCT_COST);
        assert_eq!(hard.cost(0.0), HARD_ROWS);
        let casts = [Some(square), Some(round), Some(hard)];
        assert_eq!(
            cost(&casts, 0.0),
            PRODUCT_COST + ROWS * ROW_COST + HARD_ROWS
        );
    }

    /// The share of a box blurred, summed over a fine grid of its points
    /// each weighed by the Gaussian: an oracle apart from erf.
    fn brute(shape: Edges, radii: Radii, sigma: f64, x: f64, y: f64) -> f64 {
        let [l, t, r, b] = shape;
        let step = 0.25;
        let mut total = 0.0;
        let mut py = t + step / 2.0;
        while py < b {
            if let Some((sl, sr)) = span(shape, radii, py) {
                let mut px = sl.max(l) + step / 2.0;
                while px < sr.min(r) {
                    let d2 = (px - x).powi(2) + (py - y).powi(2);
                    total += (-d2 / (2.0 * sigma * sigma)).exp();
                    px += step;
                }
            }
            py += step;
        }
        total * step * step / (2.0 * core::f64::consts::PI * sigma * sigma)
    }

    /// A small box's blur, its square corner's and a rounded corner's,
    /// against the oracle.
    #[test]
    fn a_blur_is_the_shapes_gaussian() {
        let cast = |shape, radii, sigma| Cast {
            shape,
            radii,
            sigma,
            reach: REACH * sigma,
            colour: [0.0; 3],
            alpha: 1.0,
        };
        // A 16 px badge under a 20 px blur, at its edge's middle and its
        // corner.
        let badge = [0.0, 0.0, 16.0, 16.0];
        let square = [(0.0, 0.0); 4];
        let small = cast(badge, square, 10.0);
        for (x, y) in [(16.0, 8.0), (16.0, 16.0), (24.0, 8.0), (8.0, 8.0)] {
            let want = brute(badge, square, 10.0, x, y);
            assert!((small.share(x, y) - want).abs() < 0.01, "({x}, {y})");
        }
        assert!(small.share(16.0, 8.0) < 0.35);
        // A square corner of a large box is a quarter.
        let large = cast([0.0, 0.0, 400.0, 400.0], square, 10.0);
        assert!((large.share(0.0, 0.0) - 0.25).abs() < 0.001);
        // A rounded corner, integrated down its rows.
        let shape = [0.0, 0.0, 100.0, 100.0];
        let round = [(30.0, 30.0); 4];
        let rounded = cast(shape, round, 6.0);
        for (x, y) in [(0.0, 0.0), (9.0, 9.0), (4.0, 15.0), (50.0, -2.0)] {
            let want = brute(shape, round, 6.0, x, y);
            assert!((rounded.share(x, y) - want).abs() < 0.02, "({x}, {y})");
        }
    }

    #[test]
    fn spread_keeps_small_corners_near_square() {
        assert_eq!(spread_radius(0.0, 10.0), 0.0);
        assert_eq!(spread_radius(20.0, 10.0), 30.0);
        // r = s / 2: r + s (1 - 1/8).
        assert!((spread_radius(5.0, 10.0) - 13.75).abs() < 1e-9);
        assert_eq!(spread_radius(5.0, -10.0), 0.0);
    }
}
