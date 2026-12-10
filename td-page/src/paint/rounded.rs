//! A box with rounded corners (Backgrounds 3 §5): its background within
//! its rounded border edge and its border between that and the rounded
//! padding edge, painted as opaque fills a device row at a time, a pixel
//! an edge crosses filled with the colours over it mixed by the share of
//! it each covers. td-ui draws no curve, so the paint covers the pixels
//! itself: where the corners are straight, as between them, a run of
//! rows that are alike is one fill.

use super::{Painter, Rect};
use td_math::f64 as math;
use td_pixels::{over_opaque, Fitted};

/// Rows a pixel's coverage is sampled at: its share of each sampled row
/// is exact, so a pixel is mixed in sixteenths across an edge's steep
/// part and in exact shares along it.
const SAMPLES: usize = 16;

/// The most pixels of one row an edge crosses that are mixed one by one;
/// past them the rest of the crossing is filled as the row's shape at
/// its centre gives it. A circle of radius r crosses about sqrt(2r) at
/// its top row, 100 at 5,000; a flat ellipse about rx sqrt(2 / ry), 512
/// near a horizontal radius of 1,150 over a vertical one of 10, so a wide
/// pill reaches it.
const MOST_CROSSED: i64 = 512;

/// Left, top, right, bottom, in device pixels.
pub(super) type Edges = [f64; 4];
/// Each corner's horizontal and vertical radius, in device pixels: top
/// left, top right, bottom right, bottom left.
pub(super) type Radii = [(f64, f64); 4];

/// What a rounded box paints and on what: its outer and inner edges and
/// their radii, and the colours as they show, each already through the
/// groups the box lies in.
pub(super) struct Rounded<'a> {
    pub outer: Edges,
    pub radii: Radii,
    pub inner: Edges,
    pub inner_radii: Radii,
    /// What shows where the box draws nothing.
    pub ground: u32,
    /// The background as it shows; the ground where it has none.
    pub background: u32,
    /// Whether it has a background: without one only its border is drawn.
    pub filled: bool,
    /// Each side's colour as it shows over the background: top, right,
    /// bottom, left; the background where a side draws nothing.
    pub sides: [u32; 4],
    /// Whether the sides differ in colour, so a corner's pixels take
    /// theirs one by one.
    pub parted: bool,
    /// A picture drawn in the box, whose corners outside the outer
    /// shape are covered: the box itself is then not drawn.
    pub picture: Option<Picture<'a>>,
    /// With a picture, the box it lies in, whose paint shows in the
    /// picture's corners; none, the ground.
    pub beneath: Option<&'a Rounded<'a>>,
    /// The box's outer shadows, which show where the ground would in the
    /// pixels its curve crosses; none, the ground alone.
    pub shade: Option<&'a super::shadow::Shade>,
}

/// A picture a box's rounded corners cut (Backgrounds 3 §5.3): drawn with
/// its top left at `x`, `y`, each of its pixels `factor` device pixels on
/// a side, as td-ui draws it.
pub(super) struct Picture<'a> {
    pub fitted: &'a Fitted,
    pub x: i64,
    pub y: i64,
    pub factor: usize,
}

impl Picture<'_> {
    /// The picture's pixel at device (`x`, `y`) over `ground`, as td-ui
    /// blends it; the ground past its edges.
    fn over(&self, x: i64, y: i64, ground: u32) -> u32 {
        let factor = self.factor.max(1);
        let at = |device: i64, origin: i64| {
            (device >= origin)
                .then(|| device.abs_diff(origin) / factor as u64)
                .and_then(|offset| usize::try_from(offset).ok())
        };
        let Some(top) = at(x, self.x)
            .zip(at(y, self.y))
            .and_then(|(column, row)| self.fitted.pixel(column, row))
        else {
            return ground;
        };
        let mut out = ground.to_le_bytes();
        over_opaque(&mut out, &top);
        u32::from_le_bytes(out) & 0xff_ffff
    }
}

/// Radii past their sides scaled down together, as Backgrounds 3 §5.5
/// says, so adjacent corners never overlap.
pub(super) fn fitted(radii: Radii, width: f64, height: f64) -> Radii {
    let [tl, tr, br, bl] = radii;
    let mut factor: f64 = 1.0;
    for (sum, side) in [
        (tl.0 + tr.0, width),
        (bl.0 + br.0, width),
        (tl.1 + bl.1, height),
        (tr.1 + br.1, height),
    ] {
        if sum > side && sum > 0.0 {
            factor = factor.min(side / sum);
        }
    }
    let factor = factor.max(0.0);
    radii.map(|(x, y)| (x * factor, y * factor))
}

/// The radii of the padding edge: each outer radius less the border's
/// width beside it, none below zero.
pub(super) fn inside(radii: Radii, widths: Edges) -> Radii {
    let [left, top, right, bottom] = widths;
    let [tl, tr, br, bl] = radii;
    let less = |(x, y): (f64, f64), w: f64, h: f64| ((x - w).max(0.0), (y - h).max(0.0));
    [
        less(tl, left, top),
        less(tr, right, top),
        less(br, right, bottom),
        less(bl, left, bottom),
    ]
}

/// How far a corner pulls an edge in at `depth` into its rows, of its
/// vertical radius: none at its end, all its horizontal radius at the
/// box's top or bottom.
fn inset((rx, ry): (f64, f64), depth: f64) -> f64 {
    if rx <= 0.0 || ry <= 0.0 || depth <= 0.0 {
        return 0.0;
    }
    let k = (depth / ry).min(1.0);
    rx * (1.0 - math::sqrt((1.0 - k * k).max(0.0)))
}

/// The shape's extent across at height `y`; none above or below it.
pub(super) fn span(edges: Edges, radii: Radii, y: f64) -> Option<(f64, f64)> {
    let [left, top, right, bottom] = edges;
    if !(y >= top && y < bottom) || right <= left {
        return None;
    }
    let [tl, tr, br, bl] = radii;
    let from_top = |r: (f64, f64)| top + r.1 - y;
    let from_bottom = |r: (f64, f64)| y - (bottom - r.1);
    let l = left + inset(tl, from_top(tl)).max(inset(bl, from_bottom(bl)));
    let r = right - inset(tr, from_top(tr)).max(inset(br, from_bottom(br)));
    (r > l).then_some((l, r))
}

/// The rows of `edges` whose shape is that of a straight box: below the
/// lowest end of a top corner, above the highest start of a bottom one.
fn straight(edges: Edges, radii: Radii) -> (f64, f64) {
    let [_, top, _, bottom] = edges;
    let [tl, tr, br, bl] = radii;
    (top + tl.1.max(tr.1), bottom - bl.1.max(br.1))
}

type Spans = [Option<(f64, f64)>; SAMPLES];

/// A row's spans at each sample, outer and inner, and those of the box
/// beneath a picture, if any.
struct Row {
    outer: Spans,
    inner: Spans,
    under_outer: Spans,
    under_inner: Spans,
}

/// The share of pixel `x` the spans cover.
fn share(spans: &Spans, x: i64) -> f64 {
    let (from, to) = (x as f64, x as f64 + 1.0);
    spans
        .iter()
        .flatten()
        .map(|&(l, r)| (r.min(to) - l.max(from)).max(0.0))
        .sum::<f64>()
        / SAMPLES as f64
}

impl Row {
    fn at(shape: &Rounded<'_>, y: i64) -> Self {
        let mut row = Self {
            outer: [None; SAMPLES],
            inner: [None; SAMPLES],
            under_outer: [None; SAMPLES],
            under_inner: [None; SAMPLES],
        };
        for k in 0..SAMPLES {
            let at = y as f64 + (k as f64 + 0.5) / SAMPLES as f64;
            let slots = (
                row.outer.get_mut(k),
                row.inner.get_mut(k),
                row.under_outer.get_mut(k),
                row.under_inner.get_mut(k),
            );
            let (Some(outer), Some(inner), Some(under_outer), Some(under_inner)) = slots else {
                break;
            };
            *outer = span(shape.outer, shape.radii, at);
            *inner = span(shape.inner, shape.inner_radii, at);
            if let Some(beneath) = shape.beneath {
                *under_outer = span(beneath.outer, beneath.radii, at);
                *under_inner = span(beneath.inner, beneath.inner_radii, at);
            }
        }
        row
    }
    /// The shares of pixel `x` the outer and the inner shape cover.
    fn coverage(&self, x: i64) -> (f64, f64) {
        (share(&self.outer, x), share(&self.inner, x))
    }
    /// The pixels each edge crosses, as ranges of whole pixels, ordered
    /// and merged: between them every pixel is wholly in or out of each
    /// shape, the box beneath a picture's too.
    fn crossings(&self) -> ([(i64, i64); 8], usize) {
        let mut ranges = [(0i64, 0i64); 8];
        let mut count = 0;
        for spans in [
            &self.outer,
            &self.inner,
            &self.under_outer,
            &self.under_inner,
        ] {
            for side in [0, 1] {
                let ends = spans
                    .iter()
                    .flatten()
                    .map(|&(l, r)| if side == 0 { l } else { r });
                let (low, high) = ends.fold((f64::INFINITY, f64::NEG_INFINITY), |(a, b), e| {
                    (a.min(e), b.max(e))
                });
                if low > high {
                    continue;
                }
                // An edge on a pixel boundary in every sample crosses
                // none, but parts the row there.
                let (from, to) = (math::floor(low) as i64, math::ceil(high) as i64);
                if let Some(slot) = ranges.get_mut(count) {
                    *slot = (from, to);
                    count += 1;
                }
            }
        }
        let used = ranges.get_mut(..count).unwrap_or(&mut []);
        used.sort_unstable();
        let mut merged = 0usize;
        for at in 0..count {
            let Some(&(from, to)) = ranges.get(at) else {
                break;
            };
            match merged.checked_sub(1).and_then(|last| ranges.get_mut(last)) {
                Some(last) if from <= last.1 => last.1 = last.1.max(to),
                _ => {
                    if let Some(slot) = ranges.get_mut(merged) {
                        *slot = (from, to);
                    }
                    merged += 1;
                }
            }
        }
        (ranges, merged)
    }
}

/// `from` moved toward `to` by `share` of the way, each channel rounded.
fn mix(from: u32, to: u32, share: f64) -> u32 {
    let mut out = 0u32;
    for shift in [16u32, 8, 0] {
        let channel = |c: u32| f64::from((c >> shift) & 255);
        let value = channel(from) + (channel(to) - channel(from)) * share;
        out |= (math::round(value).clamp(0.0, 255.0) as u32) << shift;
    }
    out
}

/// Pixel `x`'s colour in row `y`: the shares of it the ground, the
/// background and the border's side show over, mixed. None where the box
/// draws nothing: outside it, or where only its absent background would
/// show.
fn colour(shape: &Rounded<'_>, row: &Row, x: i64, y: i64) -> Option<u32> {
    let (outer, inner) = row.coverage(x);
    // A picture's corners: what the box beneath drew there, else the
    // ground, mixed with the picture over it where the curve crosses, the
    // picture itself left inside.
    if let Some(picture) = &shape.picture {
        if outer >= 1.0 {
            return None;
        }
        let under = match shape.beneath {
            Some(beneath) => {
                let (o, i) = (share(&row.under_outer, x), share(&row.under_inner, x));
                // Within the box beneath, its own ground; outside it, the
                // shadows there.
                drawn(beneath, o, i, x, y).unwrap_or_else(|| {
                    if o < 1.0 {
                        beneath.ground_at(x, y)
                    } else {
                        beneath.ground
                    }
                })
            }
            None => shape.ground_at(x, y),
        };
        return Some(mix(under, picture.over(x, y, under), outer));
    }
    drawn(shape, outer, inner, x, y)
}

/// What a box draws at pixel `x` of row `y`, its outer and inner shapes
/// covering those shares of it.
fn drawn(shape: &Rounded<'_>, outer: f64, inner: f64, x: i64, y: i64) -> Option<u32> {
    let inner = inner.min(outer);
    let ring = outer - inner;
    if outer <= 0.0 || (!shape.filled && ring < 1.0 / 512.0) {
        return None;
    }
    let side = shape.side(x as f64 + 0.5, y as f64 + 0.5);
    let border = shape.sides.get(side).copied().unwrap_or(shape.background);
    // Where the curve crosses, what lies outside it shows: the shadows.
    let ground = if outer < 1.0 {
        shape.ground_at(x, y)
    } else {
        shape.ground
    };
    let mut out = 0u32;
    for shift in [16u32, 8, 0] {
        let channel = |c: u32| f64::from((c >> shift) & 255);
        let value = channel(ground) * (1.0 - outer)
            + channel(shape.background) * inner
            + channel(border) * ring;
        out |= (math::round(value).clamp(0.0, 255.0) as u32) << shift;
    }
    Some(out)
}

impl Rounded<'_> {
    /// What shows beneath the box at pixel (`x`, `y`): its shadows there,
    /// else the ground.
    fn ground_at(&self, x: i64, y: i64) -> u32 {
        self.shade.map_or(self.ground, |shade| {
            shade.at(x as f64 + 0.5, y as f64 + 0.5)
        })
    }
    /// What `ground_at` costs at row `y`, in work units.
    fn ground_cost(&self, y: i64) -> usize {
        self.shade.map_or(0, |shade| shade.cost(y as f64 + 0.5))
    }
    /// Which side's border colour a point in the border takes: in a
    /// corner, the one on its side of the line from the outer corner to
    /// the inner one, as CSS 2.2 §8.5.3 joins them.
    fn side(&self, x: f64, y: f64) -> usize {
        const TOP: usize = 0;
        const RIGHT: usize = 1;
        const BOTTOM: usize = 2;
        const LEFT: usize = 3;
        let [l, t, r, b] = self.outer;
        let [il, it, ir, ib] = self.inner;
        let [tl, tr, br, bl] = self.radii;
        // Above the line from the outer corner through the inner one,
        // at the angle the two widths make, the horizontal side.
        let cut = |dx: f64, w: f64, dy: f64, h: f64, across: usize, down: usize| {
            if dy * w < dx * h {
                across
            } else {
                down
            }
        };
        // A corner's part: as far in as its radius, or its border.
        let (west, north) = (x < (l + tl.0).max(il), y < (t + tl.1).max(it));
        if west && north {
            return cut(x - l, il - l, y - t, it - t, TOP, LEFT);
        }
        let (east, north) = (x >= (r - tr.0).min(ir), y < (t + tr.1).max(it));
        if east && north {
            return cut(r - x, r - ir, y - t, it - t, TOP, RIGHT);
        }
        let (east, south) = (x >= (r - br.0).min(ir), y >= (b - br.1).min(ib));
        if east && south {
            return cut(r - x, r - ir, b - y, b - ib, BOTTOM, RIGHT);
        }
        let (west, south) = (x < (l + bl.0).max(il), y >= (b - bl.1).min(ib));
        if west && south {
            return cut(x - l, il - l, b - y, b - ib, BOTTOM, LEFT);
        }
        match (y < it, y >= ib, x < il) {
            (true, ..) => TOP,
            (_, true, _) => BOTTOM,
            (.., true) => LEFT,
            _ => RIGHT,
        }
    }
}

/// Fills of equal colour along a run of rows, merged as they come.
pub(super) struct Runs {
    pub(super) y: i64,
    pub(super) height: u32,
    pub(super) clip: Rect,
    pub(super) open: Option<(i64, i64, u32)>,
}

impl Runs {
    /// Pixels `from..to` in `colour`; none drawn for none.
    pub(super) fn add(&mut self, p: &mut Painter, from: i64, to: i64, colour: Option<u32>) {
        match (self.open, colour) {
            (Some((start, end, c)), Some(colour)) if c == colour && end == from => {
                self.open = Some((start, to, c));
            }
            _ => {
                self.flush(p);
                self.open = colour.map(|colour| (from, to, colour));
            }
        }
    }
    pub(super) fn flush(&mut self, p: &mut Painter) {
        let Some((from, to, colour)) = self.open.take() else {
            return;
        };
        let Ok(width) = u32::try_from(to - from) else {
            return;
        };
        if width == 0 {
            return;
        }
        let rect = Rect {
            x: from,
            y: self.y,
            width,
            height: self.height,
        };
        let colour = p.colour(colour);
        p.fill(rect, colour, self.clip);
    }
}

/// Pixels `from..to` of a row, wholly in or out of each shape: one run,
/// but where the border's sides differ in colour in a corner's rows,
/// whose columns beside the inner box take a side each pixel.
#[allow(clippy::too_many_arguments)]
fn solid(
    p: &mut Painter,
    runs: &mut Runs,
    shape: &Rounded<'_>,
    row: &Row,
    y: i64,
    from: i64,
    to: i64,
    pixel_cost: usize,
) -> bool {
    // A corner's part reaches as far in as its radius, or its border:
    // the box's, or beneath a picture the one it lies in.
    let parts = shape.beneath.unwrap_or(shape);
    let [l, t, r, b] = parts.outer;
    let [il, it, ir, ib] = parts.inner;
    let [tl, tr, br, bl] = parts.radii;
    let corner_row = (y as f64) < (t + tl.1.max(tr.1)).max(it)
        || (y as f64 + 1.0) > (b - bl.1.max(br.1)).min(ib);
    if !parts.parted || !corner_row {
        if !p.work(pixel_cost) {
            return false;
        }
        runs.add(p, from, to, colour(shape, row, from, y));
        return true;
    }
    let columns_left = math::ceil((l + tl.0.max(bl.0)).max(il)) as i64;
    let columns_right = math::floor((r - tr.0.max(br.0)).min(ir)) as i64;
    let mut x = from;
    while x < to {
        let beside = x < columns_left || x >= columns_right;
        if beside {
            if !p.work(pixel_cost) {
                return false;
            }
            runs.add(p, x, x + 1, colour(shape, row, x, y));
            x += 1;
        } else {
            if !p.work(pixel_cost) {
                return false;
            }
            let end = to.min(columns_right);
            runs.add(p, x, end, colour(shape, row, x, y));
            x = end;
        }
    }
    true
}

/// Work units a row costs: a unit and each span sampled, two shapes'
/// at each sample, four beneath a picture.
fn row_cost(shape: &Rounded<'_>) -> usize {
    let shapes = if shape.beneath.is_some() { 4 } else { 2 };
    1 + shapes * SAMPLES
}

/// Whether `shape` draws anything: a picture, a background, or a border
/// that shows other than the ground.
fn draws(shape: &Rounded<'_>) -> bool {
    let border = shape.inner != shape.outer && shape.sides.iter().any(|&s| s != shape.ground);
    shape.picture.is_some() || shape.filled || border
}

/// Paints `shape` within `clip`: each row the clip shows, and a run of
/// rows whose corners are behind them at once. Each row costs its spans
/// (`row_cost`) and each pixel an edge crosses a unit more, two beneath
/// a picture; past the paint's bounds it stops. A shape that draws
/// nothing costs nothing.
pub(super) fn paint(p: &mut Painter, shape: &Rounded<'_>, clip: Rect) {
    if !draws(shape) {
        return;
    }
    let Some(clip) = clip.intersection(p.damage) else {
        return;
    };
    let (row_cost, pixel_cost) = (row_cost(shape), 1 + usize::from(shape.beneath.is_some()));
    let [left, top, right, bottom] = shape.outer;
    let first = (math::floor(top) as i64).max(clip.y);
    let last = (math::ceil(bottom) as i64).min(clip.y.saturating_add(i64::from(clip.height)));
    let from = (math::floor(left) as i64).max(clip.x);
    let to = (math::ceil(right) as i64).min(clip.x.saturating_add(i64::from(clip.width)));
    // Rows below every top corner and above every bottom one, outer and
    // inner, are alike: their edges are straight and lie on whole pixels.
    let (outer_from, outer_to) = straight(shape.outer, shape.radii);
    let (inner_from, inner_to) = straight(shape.inner, shape.inner_radii);
    let (mut flat_from, mut flat_to) = (outer_from.max(inner_from), outer_to.min(inner_to));
    if let Some(beneath) = shape.beneath {
        for (from, to) in [
            straight(beneath.outer, beneath.radii),
            straight(beneath.inner, beneath.inner_radii),
        ] {
            flat_from = flat_from.max(from);
            flat_to = flat_to.min(to);
        }
    }
    let (flat_from, flat_to) = (math::ceil(flat_from) as i64, math::floor(flat_to) as i64);
    let mut y = first;
    while y < last {
        if p.cut || !p.work(row_cost) {
            return;
        }
        let height = if y >= flat_from && y < flat_to {
            flat_to.min(last) - y
        } else {
            1
        };
        let row = Row::at(shape, y);
        // A pixel mixed: its shares, and the shadows beneath it there.
        let pixel_cost =
            pixel_cost + shape.ground_cost(y) + shape.beneath.map_or(0, |b| b.ground_cost(y));
        let mut runs = Runs {
            y,
            height: u32::try_from(height).unwrap_or(1),
            clip,
            open: None,
        };
        let (crossings, count) = row.crossings();
        let mut x = from;
        for &(cross_from, cross_to) in crossings.get(..count).unwrap_or(&[]) {
            let (cross_from, cross_to) = (cross_from.max(x), cross_to.min(to));
            if cross_from > cross_to {
                continue;
            }
            if x < cross_from && !solid(p, &mut runs, shape, &row, y, x, cross_from, pixel_cost) {
                return runs.flush(p);
            }
            let mixed_to = cross_to.min(cross_from.saturating_add(MOST_CROSSED));
            for px in cross_from..mixed_to {
                // A crossed pixel's shares sum its spans.
                if !p.work(pixel_cost) {
                    return runs.flush(p);
                }
                runs.add(p, px, px + 1, colour(shape, &row, px, y));
            }
            if mixed_to < cross_to {
                runs.add(p, mixed_to, cross_to, colour(shape, &row, mixed_to, y));
            }
            x = cross_to;
        }
        if x < to && !solid(p, &mut runs, shape, &row, y, x, to, pixel_cost) {
            return runs.flush(p);
        }
        runs.flush(p);
        y = y.saturating_add(height.max(1));
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn scaled_picture_samples_are_clipped_before_blending() {
        let fitted = Fitted {
            width: 1,
            height: 1,
            bgra: vec![8, 16, 32, 128],
        };
        let picture = Picture {
            fitted: &fitted,
            x: i64::MIN,
            y: 5,
            factor: 2,
        };
        let ground = 0x204060;
        assert_eq!(picture.over(i64::MIN + 1, 6, ground), 0x303038);
        assert_eq!(picture.over(i64::MAX, 5, ground), ground);
        assert_eq!(picture.over(i64::MIN, 4, ground), ground);
    }

    #[test]
    fn radii_past_their_sides_are_scaled_together() {
        // 50% of a 100 by 40 box each way: the vertical pairs sum to 40.
        let fitted = fitted([(50.0, 20.0); 4], 100.0, 40.0);
        assert_eq!(fitted, [(50.0, 20.0); 4]);
        // Too large: scaled by the tightest side, 40 / 80.
        let fitted = super::fitted([(40.0, 40.0); 4], 100.0, 40.0);
        assert_eq!(fitted, [(20.0, 20.0); 4]);
        assert_eq!(
            inside([(10.0, 4.0); 4], [2.0, 6.0, 3.0, 1.0]),
            [(8.0, 0.0), (7.0, 0.0), (7.0, 3.0), (8.0, 3.0)]
        );
    }

    #[test]
    fn a_span_follows_its_corners() {
        let edges = [0.0, 0.0, 100.0, 50.0];
        let radii = [(10.0, 10.0), (20.0, 20.0), (0.0, 0.0), (5.0, 5.0)];
        // At the top the corners pull in their whole radii; past them
        // nothing.
        let (l, r) = span(edges, radii, 0.0).unwrap();
        assert_eq!((l, r), (10.0, 80.0));
        assert_eq!(span(edges, radii, 25.0), Some((0.0, 100.0)));
        // A circle's edge at its centre height is its side.
        let (l, _) = span(edges, radii, 10.0).unwrap();
        assert!(l.abs() < 1e-9);
        // Half way down the top left radius: 10 (1 - sqrt(3)/2).
        let (l, _) = span(edges, radii, 5.0).unwrap();
        assert!((l - 10.0 * (1.0 - 0.75f64.sqrt())).abs() < 1e-9);
        assert_eq!(span(edges, radii, -0.5), None);
        assert_eq!(span(edges, radii, 50.0), None);
    }

    /// A pixel's coverage is the share of it each shape covers: wholly
    /// in, wholly out, and half across a vertical edge.
    #[test]
    fn coverage_is_the_share_covered() {
        let shape = Rounded {
            outer: [0.5, 0.0, 10.0, 10.0],
            radii: [(0.0, 0.0); 4],
            inner: [2.0, 0.0, 8.0, 10.0],
            inner_radii: [(0.0, 0.0); 4],
            ground: 0,
            background: 0,
            filled: true,
            sides: [0; 4],
            parted: false,
            picture: None,
            beneath: None,
            shade: None,
        };
        let row = Row::at(&shape, 3);
        assert_eq!(row.coverage(0), (0.5, 0.0));
        assert_eq!(row.coverage(1), (1.0, 0.0));
        assert_eq!(row.coverage(5), (1.0, 1.0));
        assert_eq!(row.coverage(10), (0.0, 0.0));
        let (ranges, count) = row.crossings();
        // The left edge crosses pixel 0; the others part the row on whole
        // pixels.
        assert_eq!(&ranges[..count], &[(0, 1), (2, 2), (8, 8), (10, 10)]);
    }
}
