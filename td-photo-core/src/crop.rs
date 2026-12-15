//! Crop gestures over the fitted canvas, independent of the window.
use crate::library::{self, Crop};
use td_pixels::Rect;

/// A crop drag: the canvas it maps against (the develop preview's fitted
/// rectangle, captured at the press so a fit reported mid-drag cannot re-map
/// the gesture), the press anchor and the pointer's current point (both in
/// surface pixels clamped into the canvas), the aspect it is locked to (also
/// frozen at the press), and what the drag grips. The marquee (a tighten
/// drag, or a fresh crop drawn in crop-adjust) is the bounding box of anchor
/// and current, snapped to the aspect.
pub struct Drag {
    pub canvas: Rect,
    pub anchor: (i64, i64),
    pub current: (i64, i64),
    pub aspect: Aspect,
    pub grip: Grip,
}

/// What a crop drag moves. `Marquee` draws a fresh rectangle: over the
/// cropped preview it tightens the current crop (5(e)-ii); in crop-adjust it
/// is a fresh crop of the whole frame shown (8(d)). `Handle` grabs an edge,
/// corner or the interior of the crop rectangle shown over the uncropped
/// image in crop-adjust, resizing or moving `crop`, the cursor photo's crop
/// frozen at the press, in its own ten-thousandths so the edges the drag does
/// not move keep their exact value.
pub enum Grip {
    Marquee,
    Handle { zone: Zone, crop: Crop },
}

/// The part of the crop rectangle a handle drag grabs: a corner, an edge, or
/// the interior (which moves the whole rectangle).
#[derive(Clone, Copy, Eq, PartialEq)]
pub enum Zone {
    Move,
    N,
    S,
    E,
    W,
    Ne,
    Nw,
    Se,
    Sw,
}

/// The aspect a crop drag is locked to: `Free` is any shape, the rest a fixed
/// pixel ratio the drag holds. A transient crop-tool setting, not a `state`
/// field and not saved to the sidecar -- the crop's own fractions record the
/// achieved shape; the lock only shapes the next drag.
#[derive(Clone, Copy, Eq, PartialEq)]
pub enum Aspect {
    Free,
    R3_2,
    R4_3,
    R1_1,
    R16_9,
}

impl Aspect {
    /// The tokens the `aspect` action takes, each with its pixel ratio; `Free`
    /// has none.
    const ALL: &'static [(Aspect, &'static str, u32, u32)] = &[
        (Aspect::Free, "free", 0, 0),
        (Aspect::R3_2, "3:2", 3, 2),
        (Aspect::R4_3, "4:3", 4, 3),
        (Aspect::R1_1, "1:1", 1, 1),
        (Aspect::R16_9, "16:9", 16, 9),
    ];

    pub fn parse(token: &str) -> Option<Aspect> {
        Self::ALL
            .iter()
            .copied()
            .find(|(_, name, _, _)| *name == token)
            .map(|(aspect, _, _, _)| aspect)
    }

    /// The pixel ratio `(rw, rh)`, or `None` for `Free`.
    fn ratio(self) -> Option<(u32, u32)> {
        Self::ALL
            .iter()
            .copied()
            .find(|(aspect, _, _, _)| *aspect == self)
            .filter(|(_, _, rw, rh)| *rw > 0 && *rh > 0)
            .map(|(_, _, rw, rh)| (rw, rh))
    }
}

/// The marquee a drag spans: the bounding box of its anchor and current.
fn marquee_rect(drag: &Drag) -> Rect {
    let (ax, ay) = clamp_into(drag.canvas, drag.anchor.0, drag.anchor.1);
    let (cx, cy) = clamp_into(drag.canvas, drag.current.0, drag.current.1);
    let x = ax.min(cx);
    let y = ay.min(cy);
    Rect {
        x,
        y,
        width: (ax.max(cx) - x) as u32,
        height: (ay.max(cy) - y) as u32,
    }
}

/// The marquee a drag paints and commits: the plain bounding box when the drag
/// is `Free`, else snapped to its locked aspect.
pub fn marquee_now(drag: &Drag) -> Rect {
    match drag.aspect.ratio() {
        None => marquee_rect(drag),
        Some((rw, rh)) => marquee_snapped(drag, rw, rh),
    }
}

/// The marquee snapped to the pixel ratio `rw:rh`: the largest ratio box that
/// fits inside the raw bounding box of anchor and current, anchored at the press
/// corner and extending toward the pointer. Canvas pixels throughout, so the
/// ratio is the displayed image's pixel ratio; a zero raw edge stays zero (a
/// click, which `compose_crop` rejects).
fn marquee_snapped(drag: &Drag, rw: u32, rh: u32) -> Rect {
    let (ax, ay) = clamp_into(drag.canvas, drag.anchor.0, drag.anchor.1);
    let (cx, cy) = clamp_into(drag.canvas, drag.current.0, drag.current.1);
    let raw_w = (cx - ax).abs();
    let raw_h = (cy - ay).abs();
    let (rw, rh) = (i64::from(rw), i64::from(rh));
    // Reduce whichever dimension overshoots the ratio.
    let (w, h) = if raw_w * rh > raw_h * rw {
        (raw_h * rw / rh, raw_h)
    } else {
        (raw_w, raw_w * rh / rw)
    };
    Rect {
        x: if cx >= ax { ax } else { ax - w },
        y: if cy >= ay { ay } else { ay - h },
        width: w.max(0) as u32,
        height: h.max(0) as u32,
    }
}

/// A point clamped into `rect`, its far edges inclusive so a drag can end on
/// the far edge though `Rect::contains` excludes it, keeping the marquee within
/// the canvas.
pub fn clamp_into(rect: Rect, x: i64, y: i64) -> (i64, i64) {
    let far_x = rect.x.saturating_add(i64::from(rect.width));
    let far_y = rect.y.saturating_add(i64::from(rect.height));
    (x.clamp(rect.x, far_x), y.clamp(rect.y, far_y))
}

/// The crop a marquee selects: its fractions of the `canvas` composed with
/// `current`, the crop the canvas shows, so the result is a sub-region of it
/// (the whole frame in crop-adjust, `FULL_CROP`). `None` when the marquee is
/// degenerate or the composed box is under the minimum edge (`Crop::new`);
/// floor division keeps it inside `current`, so it is always inside the
/// image.
pub fn compose_crop(current: Crop, canvas: Rect, marquee: Rect) -> Option<Crop> {
    let marquee = canvas.intersection(marquee)?;
    let (w, h) = (u64::from(canvas.width), u64::from(canvas.height));
    let dx = (marquee.x - canvas.x) as u64;
    let dy = (marquee.y - canvas.y) as u64;
    let (dw, dh) = (u64::from(marquee.width), u64::from(marquee.height));
    let (cw, ch) = (u64::from(current.width), u64::from(current.height));
    // Each edge maps on its own, so a marquee to the canvas's far edge
    // reaches the crop's exactly, and its two edges never round apart.
    let nx = u64::from(current.x) + dx * cw / w;
    let ny = u64::from(current.y) + dy * ch / h;
    let right = u64::from(current.x) + (dx + dw).min(w) * cw / w;
    let bottom = u64::from(current.y) + (dy + dh).min(h) * ch / h;
    let nw = right.saturating_sub(nx);
    let nh = bottom.saturating_sub(ny);
    Crop::new(nx as u32, ny as u32, nw as u32, nh as u32).ok()
}

/// `(x, y)` moved onto the edge of `rect` it lies within `reach` of, on
/// each axis; the far edges are the ones `contains` excludes.
pub fn snap_to_edges(rect: Rect, x: i64, y: i64, reach: i64) -> (i64, i64) {
    let far_x = rect.x.saturating_add(i64::from(rect.width));
    let far_y = rect.y.saturating_add(i64::from(rect.height));
    let snap = |v: i64, near: i64, far: i64| {
        if v.saturating_sub(near) <= reach {
            near
        } else if far.saturating_sub(v) <= reach {
            far
        } else {
            v
        }
    };
    (snap(x, rect.x, far_x), snap(y, rect.y, far_y))
}

/// The whole oriented image: the crop a photo with no sidecar crop is under.
pub const FULL_CROP: Crop = Crop {
    x: 0,
    y: 0,
    width: library::CROP_UNIT,
    height: library::CROP_UNIT,
};

/// A crop mapped from its ten-thousandths of the oriented image onto `canvas`
/// surface pixels: where its rectangle is drawn over the uncropped develop.
pub fn crop_on_canvas(canvas: Rect, crop: Crop) -> Rect {
    let unit = u64::from(library::CROP_UNIT);
    let (cw, ch) = (u64::from(canvas.width), u64::from(canvas.height));
    let px = |frac: u32, span: u64| (u64::from(frac) * span / unit) as i64;
    Rect {
        x: canvas.x.saturating_add(px(crop.x, cw)),
        y: canvas.y.saturating_add(px(crop.y, ch)),
        width: px(crop.width, cw) as u32,
        height: px(crop.height, ch) as u32,
    }
}

/// The crop after a handle drag of `(dx, dy)` canvas pixels from `start`, the
/// crop frozen at the press. The delta is mapped into the crop's own
/// ten-thousandths and applied only to the edges the `zone` moves, so the edges
/// it does not move keep their exact value (no pixel round-trip): a corner
/// moves both its edges, an edge one, and `Move` translates the box. Each moved
/// edge is confined to the unit square and kept at least `MIN_CROP_EDGE` from
/// its opposite, so `Crop::new` (the safety net) accepts a valid `start`'s
/// result; a full-frame result is the whole image (`FULL_CROP`).
pub fn commit_crop(
    canvas: Rect,
    start: Crop,
    zone: Zone,
    dx: i64,
    dy: i64,
    aspect: Aspect,
) -> Option<Crop> {
    let unit = i64::from(library::CROP_UNIT);
    let min = i64::from(library::MIN_CROP_EDGE);
    // A canvas-pixel delta mapped to ten-thousandths, rounded to the nearest
    // and sign-aware, so a drag left or up maps to a negative fraction.
    let frac = |px: i64, span: u32| -> i64 {
        let span = i64::from(span);
        if span == 0 {
            return 0;
        }
        let scaled = px.clamp(-span, span) * unit;
        if scaled >= 0 {
            (scaled + span / 2) / span
        } else {
            -((-scaled + span / 2) / span)
        }
    };
    let fdx = frac(dx, canvas.width);
    let fdy = frac(dy, canvas.height);
    // A locked aspect reshapes an edge or corner drag to hold the ratio, but
    // only once the drag actually moves: a zero-delta grab keeps the free path
    // so it paints the crop already shown rather than reshaping on the press
    // (which a stationary release would then discard). `Move` is a translation,
    // ratio-independent, and a degenerate canvas is guarded against division by
    // zero -- both take the free path too.
    if !matches!(zone, Zone::Move) && (fdx != 0 || fdy != 0) {
        if let Some((rw, rh)) = aspect.ratio() {
            if canvas.width > 0 && canvas.height > 0 {
                return commit_locked(canvas, start, zone, fdx, fdy, rw, rh);
            }
        }
    }
    let mut x0 = i64::from(start.x);
    let mut y0 = i64::from(start.y);
    let mut x1 = i64::from(start.x) + i64::from(start.width);
    let mut y1 = i64::from(start.y) + i64::from(start.height);
    if let Zone::Move = zone {
        let tx = confine(fdx, -x0, unit - x1);
        let ty = confine(fdy, -y0, unit - y1);
        x0 += tx;
        x1 += tx;
        y0 += ty;
        y1 += ty;
    } else {
        if matches!(zone, Zone::W | Zone::Nw | Zone::Sw) {
            x0 = confine(x0 + fdx, 0, x1 - min);
        }
        if matches!(zone, Zone::E | Zone::Ne | Zone::Se) {
            x1 = confine(x1 + fdx, x0 + min, unit);
        }
        if matches!(zone, Zone::N | Zone::Nw | Zone::Ne) {
            y0 = confine(y0 + fdy, 0, y1 - min);
        }
        if matches!(zone, Zone::S | Zone::Sw | Zone::Se) {
            y1 = confine(y1 + fdy, y0 + min, unit);
        }
    }
    Crop::new(x0 as u32, y0 as u32, (x1 - x0) as u32, (y1 - y0) as u32).ok()
}

/// `a / b` rounded to the nearest, for `b > 0` and any sign of `a`.
fn round_div(a: i128, b: i128) -> i128 {
    if a >= 0 {
        (a + b / 2) / b
    } else {
        -((-a + b / 2) / b)
    }
}

/// The crop after a locked-aspect edge or corner drag: like `commit_crop`'s
/// free path but holding the pixel ratio `rw:rh`. Since the ratio is in canvas
/// pixels, in the crop's ten-thousandths it is `width : height =
/// rw*canvas.height : rh*canvas.width`; `h_of_w`/`w_of_h` map one edge to the
/// other. A corner drives the larger ratio box that reaches the pointer, capped
/// to the space from its fixed opposite corner; an edge sets its own axis and
/// centres the derived dimension on the crop's midline. The box is floored to a
/// ratio-preserving `MIN_CROP_EDGE`, and is `None` when even that will not fit;
/// `Crop::new` is the final safety net. `Move` never reaches here.
fn commit_locked(
    canvas: Rect,
    start: Crop,
    zone: Zone,
    fdx: i64,
    fdy: i64,
    rw: u32,
    rh: u32,
) -> Option<Crop> {
    let unit = i128::from(library::CROP_UNIT);
    let min = i128::from(library::MIN_CROP_EDGE);
    let cw = i128::from(canvas.width);
    let ch = i128::from(canvas.height);
    let rw = i128::from(rw);
    let rh = i128::from(rh);
    let h_of_w = |w: i128| round_div(w * cw * rh, ch * rw);
    let w_of_h = |h: i128| round_div(h * ch * rw, cw * rh);
    let (fdx, fdy) = (i128::from(fdx), i128::from(fdy));
    let x0 = i128::from(start.x);
    let y0 = i128::from(start.y);
    let x1 = x0 + i128::from(start.width);
    let y1 = y0 + i128::from(start.height);

    // Reconcile a raw corner box to the ratio (the larger box that reaches the
    // pointer), cap it to the space from the fixed opposite corner, then floor
    // to a ratio-preserving minimum; `None` when even the minimum will not fit.
    let corner = |raw_w: i128, raw_h: i128, aw: i128, ah: i128| -> Option<(i128, i128)> {
        let (raw_w, raw_h) = (raw_w.max(0), raw_h.max(0));
        let (mut w, mut h) = if raw_w >= w_of_h(raw_h) {
            (raw_w, h_of_w(raw_w))
        } else {
            (w_of_h(raw_h), raw_h)
        };
        if w > aw {
            w = aw;
            h = h_of_w(aw);
        }
        if h > ah {
            h = ah;
            w = w_of_h(ah);
        }
        if w < min {
            w = min;
            h = h_of_w(min);
        }
        if h < min {
            h = min;
            w = w_of_h(min);
        }
        (w >= min && h >= min && w <= aw && h <= ah).then_some((w, h))
    };

    match zone {
        Zone::Se => {
            let (w, h) = corner(x1 + fdx - x0, y1 + fdy - y0, unit - x0, unit - y0)?;
            Crop::new(x0 as u32, y0 as u32, w as u32, h as u32).ok()
        }
        Zone::Sw => {
            let (w, h) = corner(x1 - (x0 + fdx), y1 + fdy - y0, x1, unit - y0)?;
            Crop::new((x1 - w) as u32, y0 as u32, w as u32, h as u32).ok()
        }
        Zone::Ne => {
            let (w, h) = corner(x1 + fdx - x0, y1 - (y0 + fdy), unit - x0, y1)?;
            Crop::new(x0 as u32, (y1 - h) as u32, w as u32, h as u32).ok()
        }
        Zone::Nw => {
            let (w, h) = corner(x1 - (x0 + fdx), y1 - (y0 + fdy), x1, y1)?;
            Crop::new((x1 - w) as u32, (y1 - h) as u32, w as u32, h as u32).ok()
        }
        Zone::E | Zone::W => {
            // The dragged edge sets the width; the height is derived and centred
            // on the crop's horizontal midline (kept doubled to avoid a rounding
            // bias). The far vertical edges cap the centred height.
            let aw = if matches!(zone, Zone::E) {
                unit - x0
            } else {
                x1
            };
            let raw_w = if matches!(zone, Zone::E) {
                x1 + fdx - x0
            } else {
                x1 - (x0 + fdx)
            };
            let mid2 = y0 + y1;
            let ah = mid2.min(2 * unit - mid2);
            let mut w = raw_w.max(0).min(aw);
            let mut h = h_of_w(w);
            if h > ah {
                h = ah;
                w = w_of_h(ah);
            }
            if w < min {
                w = min;
                h = h_of_w(min);
            }
            if h < min {
                h = min;
                w = w_of_h(min);
            }
            if w < min || h < min || w > aw || h > ah {
                return None;
            }
            let top = (mid2 - h) / 2;
            let x = if matches!(zone, Zone::E) { x0 } else { x1 - w };
            Crop::new(x as u32, top as u32, w as u32, h as u32).ok()
        }
        Zone::N | Zone::S => {
            // Symmetric: the dragged edge sets the height, the width derived and
            // centred on the crop's vertical midline.
            let ah = if matches!(zone, Zone::S) {
                unit - y0
            } else {
                y1
            };
            let raw_h = if matches!(zone, Zone::S) {
                y1 + fdy - y0
            } else {
                y1 - (y0 + fdy)
            };
            let mid2 = x0 + x1;
            let aw = mid2.min(2 * unit - mid2);
            let mut h = raw_h.max(0).min(ah);
            let mut w = w_of_h(h);
            if w > aw {
                w = aw;
                h = h_of_w(aw);
            }
            if h < min {
                h = min;
                w = w_of_h(min);
            }
            if w < min {
                w = min;
                h = h_of_w(min);
            }
            if w < min || h < min || w > aw || h > ah {
                return None;
            }
            let left = (mid2 - w) / 2;
            let y = if matches!(zone, Zone::S) { y0 } else { y1 - h };
            Crop::new(left as u32, y as u32, w as u32, h as u32).ok()
        }
        Zone::Move => None,
    }
}

/// A value confined to `[lo, hi]` without the `clamp` panic when `hi < lo`
/// (a rectangle already at the minimum edge): the range collapses to `lo`.
fn confine(value: i64, lo: i64, hi: i64) -> i64 {
    value.max(lo).min(hi.max(lo))
}

/// The zone of the crop rectangle a press grabs, or `None` when the press is
/// off the canvas or in no zone: a corner within `grip` of two adjacent edges,
/// then a single edge along its span, then the strict interior (which moves
/// the whole rectangle). `grip` is the handle reach in surface pixels.
pub fn classify(rect: Rect, canvas: Rect, x: i64, y: i64, grip: i64) -> Option<Zone> {
    if grip < 0 || !canvas.contains(x, y) {
        return None;
    }
    let left = rect.x;
    let right = rect.x.saturating_add(i64::from(rect.width));
    let top = rect.y;
    let bottom = rect.y.saturating_add(i64::from(rect.height));
    if x < left.saturating_sub(grip)
        || x > right.saturating_add(grip)
        || y < top.saturating_sub(grip)
        || y > bottom.saturating_add(grip)
    {
        return None;
    }
    let near_l = x.abs_diff(left) <= grip as u64;
    let near_r = x.abs_diff(right) <= grip as u64;
    let near_t = y.abs_diff(top) <= grip as u64;
    let near_b = y.abs_diff(bottom) <= grip as u64;
    let zone = match (near_l, near_r, near_t, near_b) {
        (true, _, true, _) => Zone::Nw,
        (_, true, true, _) => Zone::Ne,
        (true, _, _, true) => Zone::Sw,
        (_, true, _, true) => Zone::Se,
        (true, _, _, _) => Zone::W,
        (_, true, _, _) => Zone::E,
        (_, _, true, _) => Zone::N,
        (_, _, _, true) => Zone::S,
        _ if x > left && x < right && y > top && y < bottom => Zone::Move,
        _ => return None,
    };
    Some(zone)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn extreme_drag_coordinates_are_confined_to_the_canvas() {
        let canvas = Rect {
            x: -10,
            y: 4,
            width: 120,
            height: 80,
        };
        let drag = Drag {
            canvas,
            anchor: (i64::MAX, i64::MIN),
            current: (i64::MIN, i64::MAX),
            aspect: Aspect::R3_2,
            grip: Grip::Marquee,
        };
        assert_eq!(marquee_now(&drag), canvas);
        assert_eq!(compose_crop(FULL_CROP, canvas, canvas), Some(FULL_CROP));
        assert_eq!(
            commit_crop(
                canvas,
                FULL_CROP,
                Zone::Move,
                i64::MIN,
                i64::MAX,
                Aspect::Free
            ),
            Some(FULL_CROP)
        );
    }

    #[test]
    fn clip_before_composing_with_the_existing_crop() {
        let canvas = Rect {
            x: 0,
            y: 0,
            width: 100,
            height: 100,
        };
        let outside = Rect {
            x: -20,
            width: 10,
            ..canvas
        };
        assert_eq!(compose_crop(FULL_CROP, canvas, outside), None);
        let partial = Rect {
            x: -20,
            width: 70,
            ..canvas
        };
        assert_eq!(
            compose_crop(FULL_CROP, canvas, partial),
            Some(Crop {
                width: 5000,
                ..FULL_CROP
            })
        );
    }
}
