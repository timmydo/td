//! A shading's colour at a point of shading space (ISO 32000-2
//! §8.7.4.5.3 and §8.7.4.5.4), from the stops td-pdf samples evenly along
//! it.

use td_pdf::{Rgba, ShadingKind};

/// The colour at `(x, y)`, or none where the shading paints nothing
/// there: before its start or past its end unless extended, or outside
/// every circle of a radial one.
pub(crate) fn colour(
    kind: &ShadingKind,
    extend: [bool; 2],
    stops: &[Rgba],
    x: f64,
    y: f64,
) -> Option<Rgba> {
    let t = match *kind {
        ShadingKind::Axial { x0, y0, x1, y1 } => {
            let (dx, dy) = (x1 - x0, y1 - y0);
            let length = dx * dx + dy * dy;
            if length == 0.0 || !length.is_finite() {
                return None;
            }
            ((x - x0) * dx + (y - y0) * dy) / length
        }
        ShadingKind::Radial {
            x0,
            y0,
            r0,
            x1,
            y1,
            r1,
        } => radial(x - x0, y - y0, r0, x1 - x0, y1 - y0, r1 - r0, extend)?,
    };
    if !t.is_finite() {
        return None;
    }
    let t = if t < 0.0 {
        extend[0].then_some(0.0)?
    } else if t > 1.0 {
        extend[1].then_some(1.0)?
    } else {
        t
    };
    sample(stops, t)
}

/// The largest `s` whose circle, centred `s` of the way from the first
/// centre to the second with radius `r0 + s dr`, passes through the
/// point `(px, py)` from the first centre, its radius not negative, and
/// within 0..=1 or past an end that extends.
///
/// The circle through the point solves `a s² - 2 b s + c = 0`. Its roots
/// are taken as `q / a` and `c / q`, `q = b ± √(b² - a c)` with the sign
/// of `b`, so neither subtracts two near numbers; where `a` is nothing
/// beside the terms it is made of (the circles' cone has parallel
/// sides), the equation is linear and `c / q` alone is its root. Both
/// tests are relative, so a shading's own scale does not change them.
fn radial(px: f64, py: f64, r0: f64, cx: f64, cy: f64, dr: f64, extend: [bool; 2]) -> Option<f64> {
    let a = cx * cx + cy * cy - dr * dr;
    let b = px * cx + py * cy + r0 * dr;
    let c = px * px + py * py - r0 * r0;
    let fits = |s: f64| {
        s.is_finite() && r0 + s * dr >= 0.0 && (s >= 0.0 || extend[0]) && (s <= 1.0 || extend[1])
    };
    let size = cx * cx + cy * cy + dr * dr;
    // Past binary64 anywhere, no circle is found: an overflowed term
    // would pass for a root.
    if ![size, a, b, c].iter().all(|v| v.is_finite()) {
        return None;
    }
    let linear = a.abs() <= 1e-12 * size;
    let disc = b * b - a * c;
    if !linear && (disc < 0.0 || !disc.is_finite()) {
        return None;
    }
    // Linear, the discriminant is b² and q is 2b.
    let root = if linear {
        b.abs()
    } else {
        td_math::f64::sqrt(disc)
    };
    let q = b + root.copysign(b);
    if !q.is_finite() {
        return None;
    }
    if q == 0.0 {
        // A double root at nothing; or, linear, every circle through the
        // point (it is where the circles touch), the largest the one.
        return if !linear {
            fits(0.0).then_some(0.0)
        } else if c == 0.0 && size > 0.0 {
            fits(1.0).then_some(1.0)
        } else {
            None
        };
    }
    let far = if linear { f64::NAN } else { q / a };
    let near = c / q;
    let (high, low) = if far.is_nan() {
        (near, f64::NAN)
    } else {
        (far.max(near), far.min(near))
    };
    [high, low].into_iter().find(|&s| fits(s))
}

/// The stops' colour at `t` in 0..=1, between the two it falls between.
fn sample(stops: &[Rgba], t: f64) -> Option<Rgba> {
    let last = stops.len().checked_sub(1)?;
    let at = t * last as f64;
    let index = (td_math::f64::floor(at).max(0.0) as usize).min(last);
    let low = *stops.get(index)?;
    let high = *stops.get((index + 1).min(last))?;
    let f = (at - index as f64).clamp(0.0, 1.0) as f32;
    let mix = |a: f32, b: f32| a + (b - a) * f;
    Some(Rgba {
        r: mix(low.r, high.r),
        g: mix(low.g, high.g),
        b: mix(low.b, high.b),
        a: mix(low.a, high.a),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const BLACK: Rgba = Rgba {
        r: 0.0,
        g: 0.0,
        b: 0.0,
        a: 1.0,
    };
    const WHITE: Rgba = Rgba {
        r: 1.0,
        g: 1.0,
        b: 1.0,
        a: 1.0,
    };

    #[test]
    fn an_axial_shading_runs_along_its_axis_and_extends_by_its_flags() {
        let kind = ShadingKind::Axial {
            x0: 0.0,
            y0: 0.0,
            x1: 10.0,
            y1: 0.0,
        };
        let stops = [BLACK, WHITE];
        let at = |x, extend| colour(&kind, extend, &stops, x, 5.0).map(|c| c.r);
        assert_eq!(at(5.0, [false; 2]), Some(0.5));
        assert_eq!(at(-1.0, [false; 2]), None);
        assert_eq!(at(-1.0, [true, false]), Some(0.0));
        assert_eq!(at(11.0, [false, true]), Some(1.0));
    }

    #[test]
    fn a_radial_shading_takes_the_largest_circle_through_a_point() {
        // Concentric: radius 0 to 10, so a point 5 out is half way.
        let kind = ShadingKind::Radial {
            x0: 0.0,
            y0: 0.0,
            r0: 0.0,
            x1: 0.0,
            y1: 0.0,
            r1: 10.0,
        };
        let stops = [BLACK, WHITE];
        let at = |x: f64, extend| colour(&kind, extend, &stops, x, 0.0).map(|c| c.r);
        assert_eq!(at(5.0, [false; 2]), Some(0.5));
        assert_eq!(at(12.0, [false; 2]), None);
        assert_eq!(at(12.0, [false, true]), Some(1.0));
        // Two circles side by side: outside their cone nothing is painted.
        let cone = ShadingKind::Radial {
            x0: 0.0,
            y0: 0.0,
            r0: 1.0,
            x1: 10.0,
            y1: 0.0,
            r1: 1.0,
        };
        assert!(colour(&cone, [false; 2], &stops, 5.0, 0.5).is_some());
        assert!(colour(&cone, [false; 2], &stops, 5.0, 3.0).is_none());
    }

    #[test]
    fn a_shading_reads_alike_at_any_scale() {
        let stops = [BLACK, WHITE];
        for scale in [1e-7, 1.0, 1e6] {
            // Concentric from nothing, and from a ring: half way out is
            // half way, whatever the units.
            let disc = ShadingKind::Radial {
                x0: 0.0,
                y0: 0.0,
                r0: 0.0,
                x1: 0.0,
                y1: 0.0,
                r1: scale,
            };
            let at = |kind: &ShadingKind, x: f64| colour(kind, [false; 2], &stops, x, 0.0);
            assert_eq!(at(&disc, scale / 2.0).map(|c| c.r), Some(0.5), "{scale}");
            let ring = ShadingKind::Radial {
                x0: 0.0,
                y0: 0.0,
                r0: scale,
                x1: 0.0,
                y1: 0.0,
                r1: 2.0 * scale,
            };
            let r = at(&ring, 1.5 * scale).unwrap().r;
            assert!((r - 0.5).abs() < 1e-6, "{scale}: {r}");
            assert!(at(&ring, 2.0 * scale).is_some_and(|c| (c.r - 1.0).abs() < 1e-6));
            // A cone whose sides are parallel to the axis, turned: the
            // linear case, found relative to its size.
            let (d, r0) = (scale / 2f64.sqrt(), scale);
            let tangent = ShadingKind::Radial {
                x0: 0.0,
                y0: 0.0,
                r0,
                x1: d,
                y1: d,
                r1: 2.0 * r0,
            };
            // The circle half way along passes through (√2 s, √2 s).
            let (x, y) = (2f64.sqrt() * scale, 2f64.sqrt() * scale);
            let r = colour(&tangent, [false; 2], &stops, x, y).unwrap().r;
            assert!((r - 0.5).abs() < 1e-6, "{scale}: {r}");
        }
    }

    #[test]
    fn an_axis_past_binary64_paints_nothing() {
        let kind = ShadingKind::Axial {
            x0: -1e200,
            y0: 0.0,
            x1: 1e200,
            y1: 0.0,
        };
        assert!(colour(&kind, [true; 2], &[BLACK, WHITE], 0.0, 0.0).is_none());
    }

    #[test]
    fn a_radial_shading_past_binary64_paints_nothing() {
        let stops = [BLACK, WHITE];
        // Circles of no radius along an axis whose square overflows.
        let flat = ShadingKind::Radial {
            x0: 0.0,
            y0: 0.0,
            r0: 0.0,
            x1: 1e200,
            y1: 0.0,
            r1: 0.0,
        };
        assert!(colour(&flat, [false; 2], &stops, 1.0, 5.0).is_none());
        // Finite terms whose discriminant overflows, outside the disc.
        let wide = ShadingKind::Radial {
            x0: 0.0,
            y0: 0.0,
            r0: 0.0,
            x1: 0.0,
            y1: 0.0,
            r1: 1e100,
        };
        assert!(colour(&wide, [false; 2], &stops, 2e100, 0.0).is_none());
    }

    #[test]
    fn the_point_where_tangent_circles_touch_takes_the_end() {
        // Internally tangent: every circle passes through the origin.
        let kind = ShadingKind::Radial {
            x0: 0.0,
            y0: 0.0,
            r0: 0.0,
            x1: 10.0,
            y1: 0.0,
            r1: 10.0,
        };
        let at = colour(&kind, [false; 2], &[BLACK, WHITE], 0.0, 0.0);
        assert_eq!(at.map(|c| c.r), Some(1.0));
    }
}
