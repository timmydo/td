//! The named regressions of the review of 29a22cf06: strokes that were
//! solid at 29b06a667 and have cells of winding 0 inside them since the
//! inner sides of a turn "meet". Two causes, each with its cases:
//!
//! - a closed subpath every one of whose corners meets has an overlap
//!   taken out per corner and a rectangle per side, so a point in all
//!   of them winds 0 (the square, the triangle, the 5- and 6-gon);
//! - the overlap taken out reaches h sin θ back along each segment, not
//!   h tan(θ/2), so on steps between those lengths it leaves the
//!   rectangle it is taken from (circles and arcs with a half width
//!   between one and two radii, the hook, the 24-gon).
//!
//!   cargo test --test stroke_oracle regressions

use crate::oracle::{
    arc, cell_in_arc_stroke, circle, cubics_of, holes, holes_by, pen, polygon, region, stroke_by,
    Canvas, Oracle, Sweep, GUARD,
};
use td_ui::coverage::{Affine, Region, Segment};
use td_ui::stroke::{Cap, Join, Stroke};

const IDENTITY: Affine = Affine::IDENTITY;

fn stroked(path: &[Segment], stroke: &Stroke<'_>, area: Region) -> Canvas {
    let (canvas, result, _) = stroke_by(path, &IDENTITY, stroke, area);
    assert_eq!(result, Ok(()));
    canvas
}

/// No cell wholly inside the stroke, by the oracle's pieces, reads
/// under 253.
fn assert_solid(what: &str, path: &[Segment], stroke: &Stroke<'_>, area: Region, steps: usize) {
    let canvas = stroked(path, stroke, area);
    let oracle = Oracle::new(path, stroke, steps);
    let (count, least, first) = holes_by(&canvas, &oracle, &IDENTITY);
    assert!(
        count == 0,
        "{what}: {count} cells wholly inside the stroke read under 253, {least} at least, the \
         first {first:?}"
    );
}

/// The square of side 10 from (11, 11), closed.
fn square() -> Vec<Segment> {
    vec![
        Segment::Move((11.0, 11.0)),
        Segment::Line((21.0, 11.0)),
        Segment::Line((21.0, 21.0)),
        Segment::Line((11.0, 21.0)),
        Segment::Close,
    ]
}

/// A closed square stroked wider than itself is a solid square. At
/// 29a22cf06 its middle is a hole 2 pixels square at width 12, 6 at 16
/// (640 of 676 square pixels) and the whole 10 at 20.
#[test]
fn a_closed_square_wider_than_itself_is_solid() {
    let area = region(0, 0, 32, 32);
    for (width, covered) in [(12.0, 484.0), (16.0, 676.0), (20.0, 900.0)] {
        let canvas = stroked(&square(), &pen(width, Join::Miter, Cap::Butt), area);
        let (low, high) = ((11.0 - width / 2.0) as i32, (21.0 + width / 2.0) as i32);
        for y in 0..32 {
            for x in 0..32 {
                let inside = x >= low && x < high && y >= low && y < high;
                assert_eq!(
                    canvas.get(x, y),
                    if inside { 255 } else { 0 },
                    "width {width}: cell ({x},{y})"
                );
            }
        }
        assert_eq!(canvas.area(), covered, "width {width}");
    }
    // Round and bevel joins: the square less its corners.
    for (join, covered) in [
        (Join::Round, 676.0 - (4.0 - std::f64::consts::PI) * 64.0),
        (Join::Bevel, 676.0 - 2.0 * 64.0),
    ] {
        let stroke = pen(16.0, join, Cap::Butt);
        assert_solid("the square, width 16", &square(), &stroke, area, 1);
        let got = stroked(&square(), &stroke, area).area();
        assert!(
            (got - covered).abs() < 1.0,
            "{join:?}: {got} against {covered}"
        );
    }
}

/// What must stay as it is: under a pen of 8 the square keeps its hole
/// of 2 by 2, and past twice its side (where no corner meets) it was
/// and is solid.
#[test]
fn a_closed_square_narrower_than_itself_keeps_its_hole() {
    let area = region(0, 0, 32, 32);
    let canvas = stroked(&square(), &pen(8.0, Join::Miter, Cap::Butt), area);
    assert_eq!(canvas.area(), 320.0);
    for (x, y) in [(15, 15), (16, 15), (15, 16), (16, 16)] {
        assert_eq!(canvas.get(x, y), 0);
    }
    let canvas = stroked(&square(), &pen(20.5, Join::Miter, Cap::Butt), area);
    for y in 1..31 {
        for x in 1..31 {
            assert_eq!(canvas.get(x, y), 255, "({x},{y})");
        }
    }
}

/// A closed triangle of side 20 (inradius 5.77) under round joins: at
/// 29a22cf06 column 16 reads 0 in rows 16 to 20 at width 16 and rows 14
/// to 23 at width 20, and 221 at one cell at width 12.
#[test]
fn a_closed_triangle_wider_than_its_inradius_is_solid() {
    let triangle = [
        Segment::Move((6.0, 24.0)),
        Segment::Line((26.0, 24.0)),
        Segment::Line((16.0, 6.68)),
        Segment::Close,
    ];
    for width in [12.0, 16.0, 20.0] {
        for join in [Join::Round, Join::Miter, Join::Bevel] {
            let stroke = pen(width, join, Cap::Butt);
            let what = format!("the triangle, width {width}, {join:?}");
            assert_solid(&what, &triangle, &stroke, region(0, 0, 32, 32), 1);
        }
    }
    let canvas = stroked(
        &triangle,
        &pen(16.0, Join::Round, Cap::Butt),
        region(0, 0, 32, 32),
    );
    for y in 10..24 {
        assert_eq!(canvas.get(16, y), 255, "row {y}");
    }
}

/// A regular polygon on a circle of radius `r`, centred (0.3, 0.7) off
/// a pixel corner in a region that holds its stroke.
fn centred_polygon(n: usize, r: f64, half: f64) -> (Vec<Segment>, Region) {
    let size = (2.0 * (r + half) + 8.0) as i32;
    let centre = (f64::from(size / 2) + 0.3, f64::from(size / 2) + 0.7);
    (
        polygon(centre.0, centre.1, r, n, 0.0),
        region(0, 0, size, size),
    )
}

/// Closed regular polygons of circumradius 10 under round joins. At
/// 29a22cf06 the 5-gon at half width 9 has 8 cells of hole (0 at
/// least), the 6-gon at 9.5 has 7 (4 at least): every corner meets.
#[test]
fn a_closed_pentagon_and_hexagon_wider_than_their_inradius_are_solid() {
    for (n, half) in [(5, 9.0), (6, 9.5)] {
        let (path, area) = centred_polygon(n, 10.0, half);
        let stroke = pen(2.0 * half, Join::Round, Cap::Butt);
        assert_solid(&format!("the {n}-gon"), &path, &stroke, area, 1);
    }
}

/// Polygons of many short sides, as a flattened circle is: at 29a22cf06
/// the 24-gon at half width 15 has 98 cells of hole, the 12-gon at 14
/// has 75 and the 8-gon at 12 has 37 (0 at least each). Here the
/// overlap taken out leaves the side's rectangle: h sin θ is past the
/// side's length where h tan(θ/2) is within it.
#[test]
fn a_closed_polygon_of_short_sides_wider_than_its_radius_is_solid() {
    for (n, half) in [(24, 15.0), (12, 14.0), (8, 12.0)] {
        let (path, area) = centred_polygon(n, 10.0, half);
        let stroke = pen(2.0 * half, Join::Round, Cap::Butt);
        assert_solid(&format!("the {n}-gon"), &path, &stroke, area, 1);
    }
}

/// The cells wholly inside the disc of `reach` about `centre` (three
/// quarters of a pixel in) that read under 253: how many, and the
/// least.
fn disc_holes(canvas: &Canvas, centre: (f64, f64), reach: f64) -> (usize, u8) {
    let (count, least, _) = holes(canvas, |x, y| {
        [(0.0, 0.0), (1.0, 0.0), (0.0, 1.0), (1.0, 1.0)]
            .iter()
            .all(|&(i, j)| {
                (f64::from(x) + i - centre.0).hypot(f64::from(y) + j - centre.1) < reach - 0.75
            })
    });
    (count, least)
}

fn assert_disc(radius: f64, half: f64, offset: (f64, f64)) {
    let size = (2.0 * (radius + half) + 6.0) as i32;
    let centre = (
        f64::from(size / 2) + offset.0,
        f64::from(size / 2) + offset.1,
    );
    let canvas = stroked(
        &circle(centre.0, centre.1, radius),
        &pen(2.0 * half, Join::Round, Cap::Butt),
        region(0, 0, size, size),
    );
    let (count, least) = disc_holes(&canvas, centre, radius + half);
    assert!(
        count == 0,
        "circle of radius {radius}, width {}, centred {offset:?} off a corner: {count} cells \
         inside its disc read under 253, {least} at least",
        2.0 * half
    );
}

/// A circle of radius 10 stroked wider than its diameter is a disc. At
/// 29a22cf06, centred (0.3, 0.7) off a pixel corner: 15 cells of hole
/// at width 25 (7.2 square pixels missing), 77 at 30 (50.9), 199 at 36
/// (151.6), 90 at 39.8 (51.8), the least 0 each; solid at 20, 22 and
/// from 42, where each step's inner sides pivot.
#[test]
fn a_circle_of_radius_10_from_width_25_to_40_is_a_disc() {
    for width in [25.0, 27.5, 30.0, 32.5, 35.0, 36.0, 37.5, 39.8, 40.0] {
        for offset in [(0.3, 0.7), (0.0, 0.0)] {
            assert_disc(10.0, width / 2.0, offset);
        }
    }
    // And on either side of that range, as it was.
    for width in [20.0, 22.0, 42.0, 60.0] {
        assert_disc(10.0, width / 2.0, (0.3, 0.7));
    }
}

/// Larger discs: at 29a22cf06 a circle of radius 40 at width 120 misses
/// 1041 square pixels of its disc, one of radius 100 at width 300
/// misses 7179 (a hole about 48 pixels in radius).
#[test]
fn larger_circles_wider_than_their_diameter_are_discs() {
    assert_disc(40.0, 60.0, (0.3, 0.7));
    assert_disc(25.0, 30.0, (0.3, 0.7));
    assert_disc(5.0, 7.0, (0.3, 0.7));
    assert_disc(2.0, 3.0, (0.3, 0.7));
}

#[test]
#[ignore = "long: a region of 506 pixels square"]
fn the_circle_of_radius_100_at_width_300_is_a_disc() {
    assert_disc(100.0, 150.0, (0.3, 0.7));
    assert_disc(100.0, 150.0, (0.0, 0.0));
}

/// Three quarters of a circle, open and butt, wider than its diameter:
/// the ring's three quarters and, past the centre, the sector opposite
/// (closed form). An open path, so no closing join is involved. At
/// 29a22cf06: 38 cells of hole at radius 10 and width 30 (0 at least),
/// 6 at width 24 (132 at least), 40 at radius 25 and width 60.
#[test]
fn an_open_arc_wider_than_its_diameter_is_solid() {
    for (radius, half) in [(10.0, 15.0), (10.0, 12.0), (25.0, 30.0)] {
        let size = (2.0 * (radius + half) + 6.0) as i32;
        let centre = (f64::from(size / 2) + 0.3, f64::from(size / 2) + 0.7);
        let path = arc(centre.0, centre.1, radius, 3);
        let canvas = stroked(
            &path,
            &pen(2.0 * half, Join::Round, Cap::Butt),
            region(0, 0, size, size),
        );
        let (count, least, first) = holes(&canvas, |x, y| {
            cell_in_arc_stroke(radius, half, 3, centre, x, y)
        });
        assert!(
            count == 0,
            "arc of radius {radius}, width {}: {count} cells inside its stroke read under 253, \
             {least} at least, the first {first:?}",
            2.0 * half
        );
    }
}

/// A cubic that hooks, four times larger: `M-3,2 C-3,-4 3,-4 0.5,0.5`
/// about (32, 32). At 29a22cf06 7 cells about (36, 36) read under 253
/// at width 9 (11 at least) and 16 at width 12 (0 at least). Against
/// the oracle's pieces and, about the hook, against the pen's normal
/// swept along the true cubic.
#[test]
fn a_hooked_cubic_under_a_wide_pen_is_solid() {
    let hook = [
        Segment::Move((-3.0, 2.0)),
        Segment::Cubic((-3.0, -4.0), (3.0, -4.0), (0.5, 0.5)),
    ];
    let map = Affine {
        a: 4.0,
        d: 4.0,
        e: 32.0,
        f: 32.0,
        ..Affine::IDENTITY
    };
    let area = region(0, 0, 64, 64);
    for width in [9.0, 12.0, 6.0] {
        let stroke = pen(width, Join::Round, Cap::Butt);
        let (canvas, result, _) = stroke_by(&hook, &map, &stroke, area);
        assert_eq!(result, Ok(()));
        let oracle = Oracle::new(&hook, &stroke, 96);
        let (count, least, first) = holes_by(&canvas, &oracle, &map);
        assert!(
            count == 0,
            "the hook, width {width}: {count} cells inside read under 253, {least} at least, \
             the first {first:?}"
        );
        // The second opinion, where the hook turns back on itself.
        let sweep = Sweep::new(&cubics_of(&hook), width / 2.0, 512);
        for y in 30..42 {
            for x in 30..42 {
                let a = canvas.get(x, y);
                if a < 253 {
                    let whole = sweep.cell(&map, f64::from(x), f64::from(y), 8, GUARD).2;
                    assert!(!whole, "the hook, width {width}: cell ({x},{y}) reads {a}");
                }
            }
        }
    }
}
