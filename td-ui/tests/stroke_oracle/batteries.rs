//! Seeded batteries for `Rasterizer::stroke` against the review's
//! oracle. Each battery is a function of a seed and a case count that
//! asserts one property; each has a quick test (about a second in a
//! debug build) and an `#[ignore]` long one:
//!
//!   cargo test --test stroke_oracle batteries
//!   cargo test --release --test stroke_oracle batteries -- --ignored
//!
//! A failure prints the first case as a literal path, map, stroke and
//! region, to paste into a named test.

use crate::oracle::{
    arc, holes, holes_by, inverse, pen, polygon, quarter_radii, radius_toward, random_map, region,
    stroke_by, user_for, Canvas, Oracle, Rng, CURVE_STEPS, P,
};
use td_ui::coverage::{Affine, Region, Segment};
use td_ui::stroke::{Cap, Join, Stroke};

const JOINS: &[Join] = &[Join::Miter, Join::Round, Join::Bevel];
const CAPS: &[Cap] = &[Cap::Butt, Cap::Round, Cap::Square];

/// Dash patterns in device pixels, none with a period under a pixel.
const PATTERNS: &[&[f32]] = &[
    &[3.0, 2.0],
    &[1.5],
    &[0.7, 1.9, 2.3],
    &[5.0, 1.0, 0.0, 1.0],
    &[0.0, 3.0],
    &[10.0, 0.5],
    &[2.25, 2.25, 0.5, 4.0],
    &[40.0, 7.0],
];

fn scale_of(map: &Affine) -> f64 {
    (map.a * map.d - map.b * map.c).abs().sqrt()
}

/// A polyline of 2 to 8 points within and a little about `area`, in the
/// path's units under `map`: near reversals, steps far shorter than a
/// pen, near-straight runs, spirals turning either way, zigzags, or
/// points at random; a third closed, a sixth with a second subpath.
fn polyline(rng: &mut Rng, map: &Affine, area: Region) -> Vec<Segment> {
    let (left, top) = (f64::from(area.left), f64::from(area.top));
    let count = 2 + rng.below(7);
    let style = rng.below(12);
    let mut last = (left + rng.range(4.0, 28.0), top + rng.range(4.0, 28.0));
    let mut heading = rng.range(0.0, std::f64::consts::TAU);
    let way = if rng.below(2) == 0 { 1.0 } else { -1.0 };
    let mut path = vec![];
    for i in 0..count {
        if i > 0 {
            last = match style {
                0 => (
                    last.0 - rng.range(0.2, 0.9) * rng.range(2.0, 10.0),
                    last.1 + rng.range(-1e-3, 1e-3),
                ),
                1 => (last.0 + rng.range(-0.3, 0.3), last.1 + rng.range(-0.3, 0.3)),
                2 => (
                    last.0 + rng.range(1.0, 8.0),
                    last.1 + rng.range(-1e-2, 1e-2),
                ),
                3..=5 => {
                    heading += way * rng.range(0.2, 1.4);
                    let step = rng.range(0.3, 5.0);
                    (last.0 + step * heading.cos(), last.1 + step * heading.sin())
                }
                6 | 7 => {
                    heading += if i % 2 == 0 { 1.0 } else { -1.0 } * rng.range(0.5, 2.8);
                    let step = rng.range(0.5, 9.0);
                    (last.0 + step * heading.cos(), last.1 + step * heading.sin())
                }
                _ => (left + rng.range(-4.0, 36.0), top + rng.range(-4.0, 36.0)),
            };
        }
        let p = user_for(map, last);
        path.push(if i == 0 {
            Segment::Move(p)
        } else {
            Segment::Line(p)
        });
    }
    if rng.below(3) == 0 {
        path.push(Segment::Close);
    }
    if rng.below(6) == 0 {
        let mut point = || {
            let d = (left + rng.range(0.0, 32.0), top + rng.range(0.0, 32.0));
            user_for(map, d)
        };
        let (p, q) = (point(), point());
        path.extend([Segment::Move(p), Segment::Line(q)]);
    }
    path
}

/// A random polyline case: its path, map, region, and a stroke whose
/// width and dashes are 0.2 to 12 and `PATTERNS` in device pixels.
fn polyline_case(rng: &mut Rng, dashed: bool) -> (Vec<Segment>, Affine, Region, Stroke<'static>) {
    let map = random_map(rng);
    let scale = scale_of(&map);
    let area = if rng.below(3) == 0 {
        region(-7, 5, 25, 37)
    } else {
        region(0, 0, 32, 32)
    };
    let path = polyline(rng, &map, area);
    let pattern: Vec<f32> = rng
        .pick(PATTERNS)
        .iter()
        .map(|&v| (f64::from(v) / scale) as f32)
        .collect();
    let stroke = Stroke {
        width: rng.range(0.2, 12.0) / scale,
        join: rng.pick(JOINS),
        cap: rng.pick(CAPS),
        miter_limit: rng.pick(&[1.0, 1.5, 4.0, 10.0, 100.0]),
        // Leaked: a case's pattern lives as long as its report.
        dashes: if dashed { pattern.leak() } else { &[] },
        dash_offset: if dashed {
            rng.range(-30.0, 30.0) / scale
        } else {
            0.0
        },
    };
    (path, map, area, stroke)
}

fn describe(path: &[Segment], map: &Affine, stroke: &Stroke<'_>, area: Region) -> String {
    format!("path {path:?}\n  map {map:?}\n  stroke {stroke:?}\n  region {area:?}")
}

/// Holes over `cases`: how many cases had one, the cells in all, the
/// least reading, and the first case.
#[derive(Default)]
struct Holes {
    cases: usize,
    cells: usize,
    least: Option<u8>,
    first: Option<String>,
}

impl Holes {
    fn add(
        &mut self,
        (count, least, cell): (usize, u8, Option<(i32, i32)>),
        case: impl Fn() -> String,
    ) {
        if count == 0 {
            return;
        }
        self.cases += 1;
        self.cells += count;
        self.least = Some(self.least.map_or(least, |l| l.min(least)));
        if self.first.is_none() {
            self.first = Some(format!(
                "cell {cell:?} reads {least} at least\n  {}",
                case()
            ));
        }
    }

    fn assert_none(&self, what: &str, cases: usize) {
        assert!(
            self.cells == 0,
            "{what}: {} of {cases} cases have cells wholly inside the stroke reading under 253: \
             {} cells, the least {:?}; the first:\n  {}",
            self.cases,
            self.cells,
            self.least,
            self.first.as_deref().unwrap_or_default()
        );
    }
}

// ------------------------------------------------------------- holes

/// No cell wholly inside a random polyline's stroke reads under 253.
fn holes_in_polylines(seed: u64, cases: usize, dashed: bool) {
    let mut rng = Rng(seed);
    let mut found = Holes::default();
    for _ in 0..cases {
        let (path, map, area, stroke) = polyline_case(&mut rng, dashed);
        let (canvas, result, _) = stroke_by(&path, &map, &stroke, area);
        assert_eq!(result, Ok(()), "{}", describe(&path, &map, &stroke, area));
        let oracle = Oracle::new(&path, &stroke, 1);
        found.add(holes_by(&canvas, &oracle, &map), || {
            describe(&path, &map, &stroke, area)
        });
    }
    found.assert_none(
        if dashed {
            "dashed polylines"
        } else {
            "polylines"
        },
        cases,
    );
}

#[test]
fn no_holes_in_random_polylines() {
    holes_in_polylines(0x9E37_79B9_7F4A_7C15, 1000, false);
}

#[test]
#[ignore = "long"]
fn no_holes_in_random_polylines_long() {
    for seed in [0x9E37_79B9_7F4A_7C15, 4242, 31337] {
        holes_in_polylines(seed, 3000, false);
    }
}

#[test]
fn no_holes_in_random_dashed_polylines() {
    holes_in_polylines(0x9E37_79B9_7F4A_7C15, 500, true);
}

#[test]
#[ignore = "long"]
fn no_holes_in_random_dashed_polylines_long() {
    for seed in [0x9E37_79B9_7F4A_7C15, 4242, 31337] {
        holes_in_polylines(seed, 3000, true);
    }
}

/// The smaller singular value of a map's linear part: how short a unit
/// of the path can come out in device pixels.
fn least_stretch(map: &Affine) -> f64 {
    let (s, d) = (
        map.a * map.a + map.b * map.b + map.c * map.c + map.d * map.d,
        (map.a * map.d - map.b * map.c).abs(),
    );
    ((s - (s * s - 4.0 * d * d).max(0.0).sqrt()) / 2.0)
        .max(0.0)
        .sqrt()
}

/// No cell wholly inside the stroke of a circular arc reads under 253,
/// the half width between half and four times the radius: one to four
/// quarter cubics about the path's origin, butt, under a random map, so
/// in device pixels an elliptical arc under an elliptical pen. The
/// oracle is closed-form (`in_arc_stroke`), in the path's units.
fn holes_in_arcs(seed: u64, cases: usize) {
    let mut rng = Rng(seed);
    let mut found = Holes::default();
    let area = region(0, 0, 48, 48);
    for _ in 0..cases {
        let mut map = random_map(&mut rng);
        (map.e, map.f) = (rng.range(18.0, 30.0), rng.range(18.0, 30.0));
        let scale = scale_of(&map);
        let r = rng.range(2.0, 9.0) / scale;
        let ratio = rng.range(0.5, 4.0);
        let h = r * ratio;
        let quarters = 1 + rng.below(4);
        let path = arc(0.0, 0.0, r, quarters);
        let stroke = pen(2.0 * h, rng.pick(JOINS), Cap::Butt);
        let (canvas, result, _) = stroke_by(&path, &map, &stroke, area);
        assert_eq!(result, Ok(()));
        // The guard, and the bounds' shrink, in the path's units.
        let back = inverse(&map);
        let shrink = 0.25 / least_stretch(&map);
        let inside = |x: i32, y: i32| {
            (0..36).all(|k| {
                let device = (
                    f64::from(x) + f64::from(k % 6) / 5.0,
                    f64::from(y) + f64::from(k / 6) / 5.0,
                );
                crate::oracle::in_arc_stroke(r, h, quarters, back(device), shrink)
            })
        };
        found.add(holes(&canvas, inside), || {
            format!(
                "arc(0, 0, {r}, {quarters}), half width {ratio} radii\n  {}",
                describe(&path, &map, &stroke, area)
            )
        });
    }
    found.assert_none("arcs as wide as their radius", cases);
}

#[test]
fn no_holes_in_arcs_from_half_to_four_radii_wide() {
    holes_in_arcs(0x9E37_79B9_7F4A_7C15, 150);
}

#[test]
#[ignore = "long"]
fn no_holes_in_arcs_from_half_to_four_radii_wide_long() {
    for seed in [0x9E37_79B9_7F4A_7C15, 4242, 31337] {
        holes_in_arcs(seed, 3000);
    }
}

/// No cell wholly inside a random curve's stroke reads under 253: one
/// to three lines, quadratics and cubics, a third closed, any join and
/// cap, widths to 14 device pixels. The oracle flattens for itself.
fn holes_in_curves(seed: u64, cases: usize) {
    let mut rng = Rng(seed);
    let mut found = Holes::default();
    let area = region(0, 0, 32, 32);
    for _ in 0..cases {
        let map = random_map(&mut rng);
        let scale = scale_of(&map);
        let point = |rng: &mut Rng| user_for(&map, (rng.range(-2.0, 34.0), rng.range(-2.0, 34.0)));
        let mut path = vec![Segment::Move(point(&mut rng))];
        for _ in 0..1 + rng.below(3) {
            path.push(match rng.below(3) {
                0 => Segment::Line(point(&mut rng)),
                1 => Segment::Quad(point(&mut rng), point(&mut rng)),
                _ => Segment::Cubic(point(&mut rng), point(&mut rng), point(&mut rng)),
            });
        }
        if rng.below(3) == 0 {
            path.push(Segment::Close);
        }
        let stroke = pen(
            rng.range(0.3, 14.0) / scale,
            rng.pick(JOINS),
            rng.pick(CAPS),
        );
        let (canvas, result, _) = stroke_by(&path, &map, &stroke, area);
        assert_eq!(result, Ok(()));
        let oracle = Oracle::new(&path, &stroke, CURVE_STEPS);
        found.add(holes_by(&canvas, &oracle, &map), || {
            describe(&path, &map, &stroke, area)
        });
    }
    found.assert_none("curves", cases);
}

#[test]
fn no_holes_in_random_curves() {
    holes_in_curves(0x9E37_79B9_7F4A_7C15, 12);
}

#[test]
#[ignore = "long"]
fn no_holes_in_random_curves_long() {
    for seed in [0x9E37_79B9_7F4A_7C15, 77, 991] {
        holes_in_curves(seed, 300);
    }
}

/// No cell wholly inside a closed regular polygon's stroke reads under
/// 253, the half width from just past its inradius to twice its
/// circumradius: 3 to 24 corners, each join, under a random map.
fn holes_in_polygons(seed: u64, cases: usize) {
    let mut rng = Rng(seed);
    let mut found = Holes::default();
    let area = region(0, 0, 48, 48);
    for _ in 0..cases {
        let mut map = random_map(&mut rng);
        (map.e, map.f) = (rng.range(20.0, 28.0), rng.range(20.0, 28.0));
        let scale = scale_of(&map);
        let n = rng.pick(&[3usize, 3, 4, 4, 5, 6, 8, 12, 24]);
        let r = rng.range(4.0, 10.0) / scale;
        let inradius = r * (std::f64::consts::PI / n as f64).cos();
        let h = rng.range(inradius * 1.02, r * 2.0);
        let path = polygon(0.0, 0.0, r, n, rng.range(0.0, std::f64::consts::TAU));
        let stroke = Stroke {
            miter_limit: rng.pick(&[1.0, 4.0, 10.0]),
            ..pen(2.0 * h, rng.pick(JOINS), Cap::Butt)
        };
        let (canvas, result, _) = stroke_by(&path, &map, &stroke, area);
        assert_eq!(result, Ok(()));
        let oracle = Oracle::new(&path, &stroke, 1);
        found.add(holes_by(&canvas, &oracle, &map), || {
            format!(
                "polygon of {n}, circumradius {r}, half width {h} (inradius {inradius})\n  {}",
                describe(&path, &map, &stroke, area)
            )
        });
    }
    found.assert_none("closed polygons wider than their inradius", cases);
}

#[test]
fn no_holes_in_closed_polygons_wider_than_their_inradius() {
    holes_in_polygons(0x9E37_79B9_7F4A_7C15, 120);
}

#[test]
#[ignore = "long"]
fn no_holes_in_closed_polygons_wider_than_their_inradius_long() {
    for seed in [0x9E37_79B9_7F4A_7C15, 4242, 31337] {
        holes_in_polygons(seed, 3000);
    }
}

// --------------------------------------------------------- deviation

/// How far td's cells stand from the oracle's over a battery.
#[derive(Default, Debug)]
struct Deviation {
    cells: usize,
    /// Cells the oracle has partly covered.
    edge: usize,
    signed: f64,
    absolute: f64,
    /// The most a cell reads over and under the oracle.
    over: f64,
    under: f64,
    /// Cells over by more than an eighth.
    over_eighth: usize,
    /// Cells the stroke misses by the guard that read over 2, and the
    /// first: none (a sliver the samples miss is taken from 32 by 32).
    spurious: usize,
    stray: String,
    worst: String,
}

/// The bounds the review measured (on 29a22cf06 with its holes fixed:
/// polylines mean +0.007, absolute 0.015, over 0.41, under 0.040, 0.13%
/// of cells over by an eighth; dashes +0.019, 0.026, 0.44, 0.040 and
/// 0.40%), with room.
struct Bounds {
    /// No cell reads this much under the oracle: td may over-read where
    /// like-wound pieces overlap in a fine cell, never under-read.
    under: f64,
    /// Nor this much over it.
    over: f64,
    /// The mean error of partly covered cells, signed and absolute.
    mean: f64,
    absolute: f64,
    /// The share of all cells over by more than an eighth.
    over_eighth: f64,
}

const POLYLINE_BOUNDS: Bounds = Bounds {
    under: 0.06,
    over: 0.6,
    mean: 0.02,
    absolute: 0.03,
    over_eighth: 0.004,
};

const DASH_BOUNDS: Bounds = Bounds {
    under: 0.06,
    over: 0.6,
    mean: 0.035,
    absolute: 0.045,
    over_eighth: 0.01,
};

fn deviation(seed: u64, cases: usize, dashed: bool) -> Deviation {
    let mut rng = Rng(seed);
    let mut stats = Deviation::default();
    for _ in 0..cases {
        let (path, map, area, stroke) = polyline_case(&mut rng, dashed);
        let (canvas, result, _) = stroke_by(&path, &map, &stroke, area);
        assert_eq!(result, Ok(()));
        let oracle = Oracle::new(&path, &stroke, 1);
        for y in area.top..area.bottom {
            for x in area.left..area.right {
                let (px, py) = (f64::from(x), f64::from(y));
                let got = f64::from(canvas.at(x, y)) / 255.0;
                let (mut want, any, _) = oracle.cell(&map, px, py, 8, 0.0);
                if (got - want).abs() > 0.04 {
                    want = oracle.cell(&map, px, py, 32, 0.0).0;
                }
                let stray = !any && got > 2.0 / 255.0 && oracle.outside(&map, x, y);
                if stray && !oracle.cell(&map, px, py, 32, 0.0).1 {
                    if stats.spurious == 0 {
                        stats.stray = format!(
                            "cell ({x},{y}) reads {got:.3}\n  {}",
                            describe(&path, &map, &stroke, area)
                        );
                    }
                    stats.spurious += 1;
                }
                stats.cells += 1;
                let error = got - want;
                if want > 0.004 && want < 0.996 {
                    stats.edge += 1;
                    stats.signed += error;
                    stats.absolute += error.abs();
                }
                if error > 0.125 {
                    stats.over_eighth += 1;
                }
                if -error > stats.under {
                    stats.worst = format!(
                        "cell ({x},{y}) reads {got:.3} against {want:.3}\n  {}",
                        describe(&path, &map, &stroke, area)
                    );
                }
                stats.over = stats.over.max(error);
                stats.under = stats.under.max(-error);
            }
        }
    }
    stats
}

fn assert_within(stats: &Deviation, bounds: &Bounds, what: &str) {
    let edge = stats.edge.max(1) as f64;
    let (mean, absolute) = (stats.signed / edge, stats.absolute / edge);
    let eighth = stats.over_eighth as f64 / stats.cells.max(1) as f64;
    println!(
        "{what}: {} cells, {} partly covered: mean {mean:+.4}, absolute {absolute:.4}; \
         over {:.3}, under {:.3}; {:.3}% over by an eighth; {} spurious",
        stats.cells,
        stats.edge,
        stats.over,
        stats.under,
        100.0 * eighth,
        stats.spurious
    );
    assert!(
        stats.under <= bounds.under,
        "{what}: a cell reads {:.3} under the oracle:\n  {}",
        stats.under,
        stats.worst
    );
    assert!(stats.over <= bounds.over, "{what}: over {:.3}", stats.over);
    assert!(
        stats.spurious == 0,
        "{what}: {} cells read past the stroke; the first:\n  {}",
        stats.spurious,
        stats.stray
    );
    assert!(mean.abs() <= bounds.mean, "{what}: mean {mean:+.4}");
    assert!(
        absolute <= bounds.absolute,
        "{what}: mean absolute {absolute:.4}"
    );
    assert!(
        eighth <= bounds.over_eighth,
        "{what}: {:.3}% of cells over by an eighth",
        100.0 * eighth
    );
}

#[test]
fn polylines_stand_within_the_bounds_of_the_oracle() {
    let stats = deviation(0x9E37_79B9_7F4A_7C15, 60, false);
    assert_within(&stats, &POLYLINE_BOUNDS, "polylines");
}

#[test]
#[ignore = "long"]
fn polylines_stand_within_the_bounds_of_the_oracle_long() {
    let stats = deviation(0x9E37_79B9_7F4A_7C15, 3000, false);
    assert_within(&stats, &POLYLINE_BOUNDS, "polylines");
}

#[test]
fn dashed_polylines_stand_within_the_bounds_of_the_oracle() {
    let stats = deviation(0x9E37_79B9_7F4A_7C15, 40, true);
    assert_within(&stats, &DASH_BOUNDS, "dashed polylines");
}

#[test]
#[ignore = "long"]
fn dashed_polylines_stand_within_the_bounds_of_the_oracle_long() {
    let stats = deviation(0x9E37_79B9_7F4A_7C15, 3000, true);
    assert_within(&stats, &DASH_BOUNDS, "dashed polylines");
}

// ------------------------------------------------- whole against tiles

#[derive(Clone, Copy, PartialEq)]
enum Tiled {
    Lines,
    Dashes,
    Curves,
}

const WHOLE: Region = Region {
    left: 0,
    top: 0,
    right: 48,
    bottom: 48,
};

fn tiles() -> [Region; 6] {
    [
        region(16, 16, 32, 32),
        region(0, 0, 48, 16),
        region(40, 5, 48, 13),
        region(23, 23, 24, 24),
        region(0, 30, 7, 48),
        region(31, 0, 48, 48),
    ]
}

/// The most levels a cell of a tile differs from the same cell of the
/// whole region, and the first tile past `within`.
fn tiled(path: &[Segment], map: &Affine, stroke: &Stroke<'_>, within: u8) -> (u8, Option<String>) {
    let (whole, result, _) = stroke_by(path, map, stroke, WHOLE);
    if result.is_err() {
        return (0, None);
    }
    let (mut most, mut first) = (0u8, None);
    for tile in tiles() {
        let (part, result, _) = stroke_by(path, map, stroke, tile);
        if result.is_err() {
            continue;
        }
        for y in tile.top..tile.bottom {
            for x in tile.left..tile.right {
                let (a, b) = (part.at(x, y), whole.at(x, y));
                let apart = a.abs_diff(b);
                if apart > within && first.is_none() {
                    first = Some(format!(
                        "cell ({x},{y}) reads {a} in tile {tile:?}, {b} in the whole\n  {}",
                        describe(path, map, stroke, WHOLE)
                    ));
                }
                most = most.max(apart);
            }
        }
    }
    (most, first)
}

/// A stroke drawn over a 48-pixel region and over six tiles of it is
/// the same within two levels. Paths of lines (and, for `Curves`,
/// quadratics and cubics) with a third of their points up to 10⁷ away,
/// identity and random maps about the middle; widths to 40, to 10⁶
/// with `far_pens`.
fn whole_against_tiles(seed: u64, cases: usize, kind: Tiled, far_pens: bool) {
    let mut rng = Rng(seed);
    let patterns: &[&[f32]] = &[&[3.0, 2.0], &[0.5], &[7.0, 1.0, 0.0, 2.0], &[1.25, 0.75]];
    let (mut worst, mut bad, mut first) = (0u8, 0usize, None);
    for _ in 0..cases {
        let far = rng.pick(&[0.0, 0.0, 1e2, 1e3, 1e5, 1e7]);
        let point = |rng: &mut Rng| {
            if rng.below(3) == 0 && far > 0.0 {
                let s = if rng.below(2) == 0 { -1.0 } else { 1.0 };
                let t = if rng.below(2) == 0 { -1.0 } else { 1.0 };
                (
                    (24.0 + s * rng.range(0.1, 1.0) * far) as f32,
                    (24.0 + t * rng.range(0.0, 1.0) * far) as f32,
                )
            } else {
                (rng.range(-10.0, 58.0) as f32, rng.range(-10.0, 58.0) as f32)
            }
        };
        let mut path = vec![Segment::Move(point(&mut rng))];
        for _ in 0..1 + rng.below(4) {
            let pick = if kind == Tiled::Curves {
                rng.below(4)
            } else {
                0
            };
            path.push(match pick {
                0 | 1 => Segment::Line(point(&mut rng)),
                2 => Segment::Quad(point(&mut rng), point(&mut rng)),
                _ => Segment::Cubic(point(&mut rng), point(&mut rng), point(&mut rng)),
            });
            if rng.below(8) == 0 {
                path.push(Segment::Close);
            }
            if rng.below(8) == 0 {
                path.push(Segment::Move(point(&mut rng)));
            }
        }
        let map = if rng.below(2) == 0 {
            Affine::IDENTITY
        } else {
            let mut m = random_map(&mut rng);
            m.e = 24.0 - (m.a * 24.0 + m.c * 24.0);
            m.f = 24.0 - (m.b * 24.0 + m.d * 24.0);
            m
        };
        let widths: &[f64] = if far_pens {
            &[0.5, 1.0, 3.0, 9.0, 40.0, 1e3, 1e6]
        } else {
            &[0.5, 1.0, 3.0, 9.0, 40.0]
        };
        let stroke = Stroke {
            width: rng.pick(widths),
            join: rng.pick(JOINS),
            cap: rng.pick(CAPS),
            miter_limit: rng.pick(&[1.0, 4.0, 30.0]),
            dashes: if kind == Tiled::Dashes {
                rng.pick(patterns)
            } else {
                &[]
            },
            dash_offset: rng.range(-10.0, 10.0),
        };
        let (most, case) = tiled(&path, &map, &stroke, 2);
        worst = worst.max(most);
        if let Some(case) = case {
            bad += 1;
            first.get_or_insert(case);
        }
    }
    assert!(
        bad == 0,
        "{bad} of {cases} strokes differ from their tiles by more than 2 levels, {worst} at \
         most; the first:\n  {}",
        first.unwrap_or_default()
    );
}

#[test]
fn lines_are_the_same_whole_and_in_tiles() {
    whole_against_tiles(0x9E37_79B9_7F4A_7C15, 150, Tiled::Lines, false);
}

#[test]
#[ignore = "long"]
fn lines_are_the_same_whole_and_in_tiles_long() {
    whole_against_tiles(0x9E37_79B9_7F4A_7C15, 3000, Tiled::Lines, false);
    whole_against_tiles(4242, 300, Tiled::Lines, true);
}

#[test]
fn dashes_are_the_same_whole_and_in_tiles() {
    whole_against_tiles(0x9E37_79B9_7F4A_7C15, 100, Tiled::Dashes, false);
}

#[test]
#[ignore = "long"]
fn dashes_are_the_same_whole_and_in_tiles_long() {
    whole_against_tiles(0x9E37_79B9_7F4A_7C15, 2000, Tiled::Dashes, false);
    whole_against_tiles(4242, 300, Tiled::Dashes, true);
}

#[test]
fn curves_are_the_same_whole_and_in_tiles() {
    whole_against_tiles(0x9E37_79B9_7F4A_7C15, 150, Tiled::Curves, false);
}

#[test]
#[ignore = "long"]
fn curves_are_the_same_whole_and_in_tiles_long() {
    whole_against_tiles(0x9E37_79B9_7F4A_7C15, 3000, Tiled::Curves, false);
}

/// The review's repro: a quadratic halved in the 8-pixel tile and not
/// in the whole, its split point turned about as a pivot in the one and
/// met in the other; 15 levels apart at 29a22cf06.
#[test]
fn a_quadratic_halved_in_a_small_tile_is_the_whole_s() {
    let path = [
        Segment::Move((52.73597, 27.452692)),
        Segment::Quad((54.314144, -3.574878), (1.76396, 5.5758343)),
        Segment::Line((24.050209, -9.437103)),
    ];
    let stroke = Stroke {
        miter_limit: 1.0,
        ..pen(3.0, Join::Miter, Cap::Square)
    };
    let (most, first) = tiled(&path, &Affine::IDENTITY, &stroke, 2);
    assert!(most <= 2, "{most} levels:\n  {}", first.unwrap_or_default());
}

// ----------------------------------------- cubic junctions on a circle

/// The inner edge of a stroked circle of four cubics, centred `offset`
/// off a pixel corner, against the band a half width either side of the
/// cubics themselves (16 by 16 samples): the mean error of its partly
/// covered cells, the most a cell reads over, and how many read over by
/// more than an eighth. With `window`, only the cells that far about
/// each of the four cubic junctions on the inner edge are drawn (a
/// region each), so a large circle costs little.
fn inner_edge(
    radius: f64,
    half: f64,
    offset: (f64, f64),
    window: Option<i32>,
) -> (f64, f64, usize) {
    let size = (2.0 * (radius + half) + 8.0) as i32;
    let centre = (
        f64::from(size / 2) + offset.0,
        f64::from(size / 2) + offset.1,
    );
    let path = crate::oracle::circle(centre.0, centre.1, radius);
    // The f32 the path holds.
    let centre = (f64::from(centre.0 as f32), f64::from(centre.1 as f32));
    let stroke = pen(2.0 * half, Join::Round, Cap::Butt);
    let table = quarter_radii(radius);
    let regions: Vec<Region> = match window {
        None => vec![region(0, 0, size, size)],
        Some(w) => [(1.0, 0.0), (0.0, 1.0), (-1.0, 0.0), (0.0, -1.0)]
            .iter()
            .map(|&(ux, uy)| {
                let x = (centre.0 + ux * (radius - half)) as i32;
                let y = (centre.1 + uy * (radius - half)) as i32;
                region(x - w, y - w, x + w, y + w)
            })
            .collect(),
    };
    let (mut sum, mut count, mut most, mut eighth) = (0.0, 0usize, 0.0f64, 0usize);
    for area in regions {
        let (canvas, result, _) = stroke_by(&path, &Affine::IDENTITY, &stroke, area);
        assert_eq!(result, Ok(()));
        for y in area.top..area.bottom {
            for x in area.left..area.right {
                let d = (f64::from(x) + 0.5 - centre.0).hypot(f64::from(y) + 0.5 - centre.1);
                if (d - (radius - half)).abs() > 1.5 {
                    continue;
                }
                let mut hit = 0;
                for k in 0..256 {
                    let dx = f64::from(x) + (f64::from(k % 16) + 0.5) / 16.0 - centre.0;
                    let dy = f64::from(y) + (f64::from(k / 16) + 0.5) / 16.0 - centre.1;
                    if (dx.hypot(dy) - radius_toward(&table, (dx, dy))).abs() <= half {
                        hit += 1;
                    }
                }
                let want = f64::from(hit) / 256.0;
                if want <= 0.01 || want >= 0.99 {
                    continue;
                }
                let error = f64::from(canvas.at(x, y)) / 255.0 - want;
                sum += error;
                count += 1;
                most = most.max(error);
                if error > 0.125 {
                    eighth += 1;
                }
            }
        }
    }
    (sum / count.max(1) as f64, most, eighth)
}

/// A circle's inner edge over-reads at most an eighth of a cell, also
/// where two of its cubics join: 0.195, 0.238 and 0.312 at 29a22cf06
/// for radius and half width 20/5, 100/30 and 400/200 centred (0.3,
/// 0.7) off a pixel corner, four cells each (twelve the last), where
/// the turn to and from the tangent between two cubics pivots.
fn junction_bound(circles: &[(f64, f64, Option<i32>)]) {
    let mut past = vec![];
    for &(radius, half, window) in circles {
        let (mean, most, eighth) = inner_edge(radius, half, (0.3, 0.7), window);
        if mean.abs() > 0.03 || most > 0.125 {
            past.push(format!(
                "R {radius}, half width {half}: mean {mean:+.4}, {most:.3} at most, {eighth} \
                 cells over by an eighth"
            ));
        }
    }
    assert!(
        past.is_empty(),
        "the inner edge reads over the band about the cubics:\n  {}",
        past.join("\n  ")
    );
}

#[test]
fn a_circles_cubic_junctions_over_read_at_most_an_eighth() {
    junction_bound(&[
        (20.0, 5.0, None),
        (100.0, 30.0, Some(12)),
        (400.0, 200.0, Some(12)),
    ]);
}

#[test]
#[ignore = "long"]
fn a_circles_cubic_junctions_over_read_at_most_an_eighth_long() {
    junction_bound(&[
        (20.0, 5.0, None),
        (100.0, 30.0, None),
        (192.0, 21.0, None),
        (400.0, 200.0, None),
        (768.0, 85.0, None),
    ]);
}

/// Lines running on into curves exactly along their tangents, under a
/// rotation of half a radian: a rounded rectangle of corner radius `r`
/// from (12, 12) to (52, 40), begun mid-way along its top so that it
/// closes along a line; a line, a quarter circle and a line; a line, a
/// quadratic of legs 2r (bending at most to √2 r, past the pens' half
/// widths) and a line.
fn smooth_junctions(r: f32) -> [Vec<Segment>; 3] {
    let k = r * 0.552_284_8;
    let (l, t, rt, b) = (12.0, 12.0, 52.0, 40.0);
    let rounded = vec![
        Segment::Move((32.0, t)),
        Segment::Line((rt - r, t)),
        Segment::Cubic((rt - r + k, t), (rt, t + r - k), (rt, t + r)),
        Segment::Line((rt, b - r)),
        Segment::Cubic((rt, b - r + k), (rt - r + k, b), (rt - r, b)),
        Segment::Line((l + r, b)),
        Segment::Cubic((l + r - k, b), (l, b - r + k), (l, b - r)),
        Segment::Line((l, t + r)),
        Segment::Cubic((l, t + r - k), (l + r - k, t), (l + r, t)),
        Segment::Line((32.0, t)),
        Segment::Close,
    ];
    let arc = vec![
        Segment::Move((l, t)),
        Segment::Line((rt - r, t)),
        Segment::Cubic((rt - r + k, t), (rt, t + r - k), (rt, t + r)),
        Segment::Line((rt, b)),
    ];
    let quad = vec![
        Segment::Move((l, t)),
        Segment::Line((rt - 2.0 * r, t)),
        Segment::Quad((rt, t), (rt, t + 2.0 * r)),
        Segment::Line((rt, b)),
    ];
    [rounded, arc, quad]
}

/// Where a line runs on into a curve along its tangent, the curve's
/// first turn waits, and its first step turns from the line in one
/// corner, the line's length behind it, so their inner sides meet: no
/// cell reads more than 12 levels off the oracle (8 at most as made).
/// A corner of no turn made first leaves nothing behind the step, which
/// then pivots, and reads 15 to 26 levels over on the rounded rectangles
/// (r 3 to 12, widths 4 to 20).
#[test]
fn a_line_running_on_into_a_curve_meets_its_first_step() {
    let (sin, cos) = 0.5f64.sin_cos();
    let map = Affine {
        a: cos,
        b: sin,
        c: -sin,
        d: cos,
        e: 10.0,
        f: -5.0,
    };
    let area = region(0, 0, 64, 52);
    let mut past = vec![];
    for (r, width) in [
        (3.0, 4.0),
        (5.0, 6.0),
        (5.0, 8.0),
        (8.0, 10.0),
        (12.0, 14.0),
        (12.0, 20.0),
    ] {
        for path in smooth_junctions(r) {
            let stroke = pen(width, Join::Miter, Cap::Butt);
            let (canvas, result, _) = stroke_by(&path, &map, &stroke, area);
            assert_eq!(result, Ok(()));
            let oracle = Oracle::new(&path, &stroke, CLOSING_STEPS);
            for y in area.top..area.bottom {
                for x in area.left..area.right {
                    let (got, (px, py)) = (canvas.at(x, y), (f64::from(x), f64::from(y)));
                    let off = |want: f64| (f64::from(got) - want * 255.0).abs() > 12.0;
                    let mut want = oracle.cell(&map, px, py, 6, 0.0).0;
                    if off(want) {
                        want = oracle.cell(&map, px, py, 24, 0.0).0;
                    }
                    if off(want) {
                        past.push(format!(
                            "({x},{y}) reads {got} against {:.0}\n  {}",
                            want * 255.0,
                            describe(&path, &map, &stroke, area)
                        ));
                    }
                }
            }
        }
    }
    assert!(
        past.is_empty(),
        "{} cells; the first {}",
        past.len(),
        past.first().map(String::as_str).unwrap_or_default()
    );
}

/// The ring td-ui's own test pins (radius 10, width 4), whole: within a
/// fiftieth on the mean and an eighth at most, as it is at 29a22cf06.
#[test]
fn the_pinned_ring_keeps_its_inner_edge() {
    for offset in [(0.3, 0.7), (0.0, 0.0), (0.5, 0.5)] {
        let (mean, most, _) = inner_edge(10.0, 2.0, offset, None);
        assert!(
            mean.abs() <= 0.02 && most <= 0.125,
            "{offset:?}: {mean} {most}"
        );
    }
}

// ------------------------------------------------- the oracle itself

/// The oracle against shapes known outright: a butt line is its
/// rectangle, cell for cell, with both masks; a dashed one is its
/// dashes; and the spec's dash positions at an offset, an odd list and
/// a negative offset.
#[test]
fn the_oracle_answers_for_what_is_known() {
    let area = region(0, 0, 16, 16);
    let line = [Segment::Move((2.0, 8.0)), Segment::Line((14.0, 8.0))];
    let stroke = pen(4.0, Join::Miter, Cap::Butt);
    let want = crate::oracle::expected(&line, &Affine::IDENTITY, &stroke, area);
    let (canvas, result, _) = stroke_by(&line, &Affine::IDENTITY, &stroke, area);
    assert_eq!(result, Ok(()));
    for y in 0..16 {
        for x in 0..16 {
            let i = (y * 16 + x) as usize;
            let within = (2..14).contains(&x) && (6..10).contains(&y);
            assert_eq!(want.coverage[i], if within { 1.0 } else { 0.0 });
            // A cell at the rectangle's edge is neither wholly inside nor
            // missed by the guard.
            let deep = (3..13).contains(&x) && (7..9).contains(&y);
            let clear = !(1..15).contains(&x) || !(5..11).contains(&y);
            assert_eq!(want.inside[i], deep, "({x},{y})");
            assert_eq!(want.outside[i], clear, "({x},{y})");
            assert_eq!(canvas.get(x, y), if within { 255 } else { 0 });
        }
    }
    let dashed = Stroke {
        dashes: &[3.0, 2.0],
        ..stroke
    };
    let want = crate::oracle::expected(&line, &Affine::IDENTITY, &dashed, area);
    let (canvas, _, _) = stroke_by(&line, &Affine::IDENTITY, &dashed, area);
    for (i, share) in want.coverage.iter().enumerate() {
        assert_eq!(f64::from(canvas.alpha[i]) / 255.0, *share, "cell {i}");
    }
    assert_eq!(
        crate::oracle::dash_positions(12.0, &[3.0, 2.0], 0.0),
        [(0.0, 3.0), (5.0, 8.0), (10.0, 12.0)]
    );
    // An odd list is doubled: 3 on, 3 off; an offset of 4 starts in the
    // gap, 2 from its end; one of -1 a unit before the pattern's start.
    assert_eq!(
        crate::oracle::dash_positions(12.0, &[3.0], 4.0),
        [(2.0, 5.0), (8.0, 11.0)]
    );
    assert_eq!(
        crate::oracle::dash_positions(6.0, &[3.0, 2.0], -1.0),
        [(1.0, 4.0)]
    );
    // An offset on a dash's end starts with that dash at no length.
    assert_eq!(
        crate::oracle::dash_positions(4.0, &[3.0, 2.0], 3.0),
        [(0.0, 0.0), (2.0, 4.0)]
    );
}

// ------------------------------------------------- near-smooth closings

/// Kinks at closings, as multiples of the threshold `near` joins within.
const KINKS: &[f64] = &[0.9, 0.999, 1.001, 1.1, 2.0];

/// Patterns for closings, long dashes among them, so that one runs on
/// across the start.
const CLOSING_PATTERNS: &[&[f32]] = &[
    &[20.0, 5.0],
    &[30.0, 3.0],
    &[3.0, 2.0],
    &[7.0, 1.0, 0.0, 2.0],
];

/// The oracle's steps a curve: its chords keep to a fiftieth of a pixel
/// of curves 28 pixels across.
const CLOSING_STEPS: usize = 48;

/// A map of one of four kinds (a mirror, a swap of the axes, a rotation
/// and a skew) scaled by a half to two and placed at the region's
/// middle.
fn closing_map(rng: &mut Rng) -> Affine {
    let s = rng.range(0.5, 2.0);
    let (a, b, c, d) = match rng.below(4) {
        0 => (-s, 0.0, 0.0, s),
        1 => (0.0, s, s, 0.0),
        2 => {
            let t = rng.range(0.0, std::f64::consts::TAU);
            (s * t.cos(), s * t.sin(), -s * t.sin(), s * t.cos())
        }
        _ => (s, 0.0, s * rng.range(-0.8, 0.8), s),
    };
    Affine {
        a,
        b,
        c,
        d,
        e: 24.0,
        f: 24.0,
    }
}

/// A closed path about the path's origin, `size` across, whose closing
/// turn (from the last segment's end on into the first's start) is
/// `kink` times the most `near` joins smoothly for half width `half`
/// under `map`: 1 - cos θ = 1 / (32 h F), F the map's Frobenius norm.
/// Either a line, a loop and a cubic ending into the line's start, or
/// a cubic, a quad and a line ending into the cubic's.
fn kinked(rng: &mut Rng, map: &Affine, half: f64, kink: f64, size: f64) -> Vec<Segment> {
    let frobenius = map.a.hypot(map.b).hypot(map.c.hypot(map.d));
    let threshold = 1.0 / (32.0 * half * frobenius);
    let angle = (1.0 - kink * threshold).clamp(-1.0, 1.0).acos();
    let angle = if rng.below(2) == 0 { angle } else { -angle };
    let point = |rng: &mut Rng| (rng.range(-size, size), rng.range(-size, size));
    let narrow = |p: P| (p.0 as f32, p.1 as f32);
    // The start in f32, so that the directions are taken from it.
    let start = narrow(point(rng));
    let at = (f64::from(start.0), f64::from(start.1));
    let heading = rng.range(0.0, std::f64::consts::TAU);
    let out = (heading.cos(), heading.sin());
    let (cos, sin) = (angle.cos(), angle.sin());
    let arrive = (out.0 * cos - out.1 * sin, out.0 * sin + out.1 * cos);
    let reach = rng.range(0.3, 1.0) * size;
    let along = |d: P, k: f64| narrow((at.0 + d.0 * k, at.1 + d.1 * k));
    let (one, two, three) = (point(rng), point(rng), point(rng));
    if rng.below(2) == 0 {
        let end = along(out, reach);
        vec![
            Segment::Move(start),
            Segment::Line(end),
            Segment::Cubic(narrow(one), narrow(two), end),
            Segment::Cubic(narrow(three), along(arrive, -reach / 2.0), start),
            Segment::Close,
        ]
    } else {
        vec![
            Segment::Move(start),
            Segment::Cubic(along(out, reach / 2.0), narrow(one), narrow(two)),
            Segment::Quad(narrow(three), along(arrive, -reach)),
            Segment::Line(start),
            Segment::Close,
        ]
    }
}

/// The cells reading past 2 levels that no piece of any oracle comes
/// within 2 pixels of: how many, and the first.
fn spilled(canvas: &Canvas, oracles: &[&Oracle], map: &Affine) -> (usize, Option<(i32, i32)>) {
    let (mut count, mut first) = (0, None);
    for y in WHOLE.top..WHOLE.bottom {
        for x in WHOLE.left..WHOLE.right {
            if canvas.at(x, y) > 2 && oracles.iter().all(|o| o.far(map, x, y, 2.0)) {
                count += 1;
                first.get_or_insert((x, y));
            }
        }
    }
    (count, first)
}

/// Closed paths turning on into their start within, at and past the
/// tolerance a smooth join is made within: no cell more than 2 pixels
/// past the oracle's pieces reads (a dashed stroke's oracle: its
/// undashed stroke, with a round one √2 as wide to hold any dash's
/// square cap), none wholly inside reads under 253 (undashed alone: the
/// oracle cuts dashes on curves at its own phase), and tiles read as the
/// whole within 2 levels.
fn near_smooth_closings(seed: u64, cases: usize, dashed: bool) {
    let mut rng = Rng(seed);
    let mut past = vec![];
    for case in 0..cases {
        let map = closing_map(&mut rng);
        let scale = scale_of(&map);
        let kink = KINKS[case % KINKS.len()];
        let width = rng.range(0.5, 20.0) / scale;
        let path = kinked(&mut rng, &map, width / 2.0, kink, 14.0 / scale);
        let stroke = Stroke {
            width,
            join: rng.pick(JOINS),
            cap: rng.pick(CAPS),
            miter_limit: rng.pick(&[1.0, 4.0, 10.0]),
            dashes: if dashed {
                rng.pick(CLOSING_PATTERNS)
            } else {
                &[]
            },
            dash_offset: rng.range(-10.0, 10.0),
        };
        let (canvas, result, _) = stroke_by(&path, &map, &stroke, WHOLE);
        assert_eq!(result, Ok(()));
        let describe = || format!("kink {kink}: {}", describe(&path, &map, &stroke, WHOLE));
        let undashed = Stroke {
            dashes: &[],
            ..stroke
        };
        let oracle = Oracle::new(&path, &undashed, CLOSING_STEPS);
        let (spills, first) = if dashed {
            let round = Stroke {
                width: width * std::f64::consts::SQRT_2,
                join: Join::Round,
                ..undashed
            };
            let wide = Oracle::new(&path, &round, CLOSING_STEPS);
            spilled(&canvas, &[&oracle, &wide], &map)
        } else {
            spilled(&canvas, &[&oracle], &map)
        };
        if spills > 0 {
            past.push(format!(
                "{spills} cells spilled, the first {first:?}\n  {}",
                describe()
            ));
        }
        if !dashed {
            let (holes, least, first) = holes_by(&canvas, &oracle, &map);
            if holes > 0 {
                past.push(format!(
                    "{holes} holes, the least {least}, the first {first:?}\n  {}",
                    describe()
                ));
            }
        }
        if let (_, Some(case)) = tiled(&path, &map, &stroke, 2) {
            past.push(format!("kink {kink}: {case}"));
        }
    }
    assert!(
        past.is_empty(),
        "{} of {cases} closings; the first:\n  {}",
        past.len(),
        past.first().map(String::as_str).unwrap_or_default()
    );
}

#[test]
fn near_smooth_closings_are_closed() {
    near_smooth_closings(0x9E37_79B9_7F4A_7C15, 60, false);
}

#[test]
#[ignore = "long"]
fn near_smooth_closings_are_closed_long() {
    near_smooth_closings(0x9E37_79B9_7F4A_7C15, 3000, false);
}

#[test]
fn near_smooth_dashed_closings_are_closed() {
    near_smooth_closings(0x9E37_79B9_7F4A_7C15, 40, true);
}

#[test]
#[ignore = "long"]
fn near_smooth_dashed_closings_are_closed_long() {
    near_smooth_closings(0x9E37_79B9_7F4A_7C15, 3000, true);
}
