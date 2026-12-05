#![forbid(unsafe_code)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

//! Area and pixel oracles for strokes: each shape against the fill of the
//! polygon it should be, or its closed-form area, and every refusal.

use std::f64::consts::PI;
use td_ui::coverage::{
    Affine, ClipRect, FillError, Rasterizer, Region, Rule, Segment, Spans, Work, DEFAULT_FILL_WORK,
    MAX_FILL_EDGES,
};
use td_ui::stroke::{Cap, Join, Stroke};

/// A cover's reports gathered into the region's cells, each checked to
/// be inside it, after the report before it and over no cell twice.
struct Canvas {
    region: Region,
    alpha: Vec<u8>,
    reported: Vec<bool>,
    after: (i32, i32),
}

impl Canvas {
    fn new(region: Region) -> Self {
        let cells = ((region.right - region.left) * (region.bottom - region.top)) as usize;
        Self {
            region,
            alpha: vec![0; cells],
            reported: vec![false; cells],
            after: (i32::MIN, i32::MIN),
        }
    }

    fn width(&self) -> i32 {
        self.region.right - self.region.left
    }

    fn get(&self, x: i32, y: i32) -> u8 {
        self.alpha[(y * self.width() + x) as usize]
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

    fn area(&self) -> f64 {
        self.alpha.iter().map(|&a| f64::from(a) / 255.0).sum()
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

struct Nothing;

impl Spans for Nothing {
    fn span(&mut self, _: i32, _: i32, _: &[u8]) {}
    fn solid(&mut self, _: i32, _: i32, _: u32, _: u8) {}
}

fn region(left: i32, top: i32, right: i32, bottom: i32) -> Region {
    Region {
        left,
        top,
        right,
        bottom,
    }
}

fn pen(width: f64, join: Join, cap: Cap) -> Stroke<'static> {
    Stroke {
        width,
        join,
        cap,
        miter_limit: 4.0,
        dashes: &[],
        dash_offset: 0.0,
    }
}

fn stroke_by(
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

fn stroked(path: &[Segment], stroke: &Stroke<'_>, area: Region) -> Canvas {
    let (canvas, stroked, _) = stroke_by(path, &Affine::IDENTITY, stroke, area);
    assert_eq!(stroked, Ok(()));
    canvas
}

/// The fill of closed polygons, each its own subpath.
fn filled(polygons: &[&[(f64, f64)]], rule: Rule, area: Region) -> Canvas {
    let mut path = vec![];
    for polygon in polygons {
        let point = |&(x, y): &(f64, f64)| (x as f32, y as f32);
        path.push(Segment::Move(point(&polygon[0])));
        path.extend(polygon[1..].iter().map(|p| Segment::Line(point(p))));
        path.push(Segment::Close);
    }
    let mut canvas = Canvas::new(area);
    let mut work = Work::new(DEFAULT_FILL_WORK);
    Rasterizer::new()
        .fill(
            &UNLIMITED,
            path,
            &Affine::IDENTITY,
            rule,
            area,
            &mut work,
            &mut canvas,
        )
        .unwrap();
    canvas
}

fn rect(left: f64, top: f64, right: f64, bottom: f64) -> [(f64, f64); 4] {
    [(left, top), (right, top), (right, bottom), (left, bottom)]
}

/// Every cell within `within` of the other canvas's.
fn assert_alike(canvas: &Canvas, other: &Canvas, within: u8) {
    for (i, (&a, &b)) in canvas.alpha.iter().zip(&other.alpha).enumerate() {
        let (x, y) = (i as i32 % canvas.width(), i as i32 / canvas.width());
        assert!(a.abs_diff(b) <= within, "cell {x},{y}: {a} against {b}");
    }
}

fn line(from: (f32, f32), to: (f32, f32)) -> Vec<Segment> {
    vec![Segment::Move(from), Segment::Line(to)]
}

#[test]
fn a_butt_line_is_its_rectangle_and_a_hairline_its_area() {
    let area = region(0, 0, 16, 16);
    let canvas = stroked(
        &line((3.0, 8.0), (13.0, 8.0)),
        &pen(3.0, Join::Miter, Cap::Butt),
        area,
    );
    let expected = filled(&[&rect(3.0, 6.5, 13.0, 9.5)], Rule::NonZero, area);
    assert_alike(&canvas, &expected, 0);
    // Its half-covered rows round to 128 of 255.
    assert!((canvas.area() - 30.0).abs() < 0.05, "{}", canvas.area());
    // Slanted: the rectangle its two sides and butt ends bound.
    let (from, to) = ((2.0, 3.0), (12.0, 11.0));
    let canvas = stroked(
        &line((2.0, 3.0), (12.0, 11.0)),
        &pen(2.0, Join::Miter, Cap::Butt),
        area,
    );
    let length = (10.0f64).hypot(8.0);
    let n = (-8.0 / length, 10.0 / length);
    let corners = [
        (from.0 + n.0, from.1 + n.1),
        (to.0 + n.0, to.1 + n.1),
        (to.0 - n.0, to.1 - n.1),
        (from.0 - n.0, from.1 - n.1),
    ];
    assert_alike(&canvas, &filled(&[&corners], Rule::NonZero, area), 1);
    // A hairline a quarter pixel wide covers a quarter of each cell.
    let canvas = stroked(
        &line((2.0, 8.5), (14.0, 8.5)),
        &pen(0.25, Join::Miter, Cap::Butt),
        area,
    );
    assert!((canvas.area() - 3.0).abs() < 0.05, "{}", canvas.area());
}

#[test]
fn round_caps_add_a_disc_and_square_caps_a_square() {
    let area = region(0, 0, 16, 16);
    let path = line((4.0, 8.0), (12.0, 8.0));
    let round = stroked(&path, &pen(4.0, Join::Miter, Cap::Round), area);
    let expected = 8.0 * 4.0 + PI * 4.0;
    assert!((round.area() - expected).abs() < 0.3, "{}", round.area());
    let square = stroked(&path, &pen(4.0, Join::Miter, Cap::Square), area);
    let expected = filled(&[&rect(2.0, 6.0, 14.0, 10.0)], Rule::NonZero, area);
    assert_alike(&square, &expected, 0);
}

#[test]
fn square_dot_scratch_uses_the_stroke_callers_allowance() {
    let area = region(0, 0, 16, 16);
    let path = [Segment::Move((8.0, 8.0)), Segment::Close];
    let pen = pen(4.0, Join::Miter, Cap::Square);
    let expected = stroked(&path, &pen, area);
    for attempts in 0..64 {
        let mut raster = Rasterizer::new();
        let draw = |raster: &mut Rasterizer, admission: &td_alloc::Alloc| {
            let mut canvas = Canvas::new(area);
            let mut work = Work::new(DEFAULT_FILL_WORK);
            td_alloc::with_reservation_limit(0, || {
                raster.stroke(
                    admission,
                    path,
                    &Affine::IDENTITY,
                    &pen,
                    area,
                    &mut work,
                    &mut canvas,
                )
            })?;
            Ok::<_, FillError>(canvas.alpha)
        };
        match draw(&mut raster, &td_alloc::Alloc::new(attempts)) {
            Ok(alpha) => {
                assert!(attempts > 0);
                assert_eq!(alpha, expected.alpha);
                return;
            }
            Err(error) => {
                assert_eq!(error, FillError::Alloc);
                assert_eq!(draw(&mut raster, &UNLIMITED).unwrap(), expected.alpha);
            }
        }
    }
    panic!("stroke did not complete within the test allowance");
}

#[test]
fn a_zero_length_subpath_is_a_dot_under_round_and_square_caps_only() {
    let area = region(0, 0, 16, 16);
    let dots: [&[Segment]; 2] = [
        &[Segment::Move((8.0, 8.0)), Segment::Close],
        &[Segment::Move((8.0, 8.0)), Segment::Line((8.0, 8.0))],
    ];
    for path in dots {
        let square = stroked(path, &pen(4.0, Join::Miter, Cap::Square), area);
        let expected = filled(&[&rect(6.0, 6.0, 10.0, 10.0)], Rule::NonZero, area);
        assert_alike(&square, &expected, 0);
        let round = stroked(path, &pen(4.0, Join::Miter, Cap::Round), area);
        assert!((round.area() - PI * 4.0).abs() < 0.3, "{}", round.area());
        let butt = stroked(path, &pen(4.0, Join::Miter, Cap::Butt), area);
        assert_eq!(butt.area(), 0.0);
    }
    // A moveto alone is not stroked.
    let lone = stroked(
        &[Segment::Move((8.0, 8.0))],
        &pen(4.0, Join::Miter, Cap::Round),
        area,
    );
    assert_eq!(lone.area(), 0.0);
    // A square dot lies along the direction before it.
    let path = [
        Segment::Move((1.0, 1.0)),
        Segment::Line((3.0, 3.0)),
        Segment::Move((10.0, 10.0)),
        Segment::Close,
    ];
    let canvas = stroked(&path, &pen(1.0, Join::Miter, Cap::Butt), area);
    assert_eq!(canvas.get(10, 10), 0);
    let canvas = stroked(&path, &pen(4.0, Join::Miter, Cap::Square), area);
    let r = 2.0 * std::f64::consts::SQRT_2;
    let diamond = [
        (10.0, 10.0 - r),
        (10.0 + r, 10.0),
        (10.0, 10.0 + r),
        (10.0 - r, 10.0),
    ];
    let line_part = stroked(&path[..2], &pen(4.0, Join::Miter, Cap::Square), area);
    for y in 6..16 {
        for x in 6..16 {
            if line_part.get(x, y) == 0 {
                let expected = filled(&[&diamond], Rule::NonZero, area).get(x, y);
                assert!(canvas.get(x, y).abs_diff(expected) <= 1, "{x},{y}");
            }
        }
    }
}

/// A line along +x to (10, 8), then 5 along (-0.6, 0.8): the angle
/// between the two is acos(0.6), and its miter ratio 1 / sin(θ / 2) is
/// √5.
fn vee() -> Vec<Segment> {
    vec![
        Segment::Move((2.0, 8.0)),
        Segment::Line((10.0, 8.0)),
        Segment::Line((7.0, 12.0)),
    ]
}

#[test]
fn a_miter_past_its_limit_is_the_bevel_and_within_it_adds_its_tip() {
    let area = region(0, 0, 16, 16);
    let with = |join, limit| {
        let stroke = Stroke {
            miter_limit: limit,
            ..pen(2.0, join, Cap::Butt)
        };
        stroked(&vee(), &stroke, area)
    };
    let bevel = with(Join::Bevel, 4.0);
    assert_alike(&with(Join::Miter, 2.2), &bevel, 0);
    // The tip's triangle past the bevel: with the outer offsets a and b
    // and the tip t, all a unit from the vertex.
    let (p, va, vb) = ((10.0, 8.0), (0.0, -1.0), (0.8, 0.6));
    let cosine: f64 = 0.0 * 0.8 + -0.6;
    let tip = (
        p.0 + (va.0 + vb.0) / (1.0 + cosine),
        p.1 + (va.1 + vb.1) / (1.0 + cosine),
    );
    let (a, b) = ((p.0 + va.0, p.1 + va.1), (p.0 + vb.0, p.1 + vb.1));
    let triangle = ((tip.0 - a.0) * (b.1 - a.1) - (b.0 - a.0) * (tip.1 - a.1)).abs() / 2.0;
    let miter = with(Join::Miter, 2.3);
    assert!(
        (miter.area() - bevel.area() - triangle).abs() < 0.02,
        "{} {} {triangle}",
        miter.area(),
        bevel.area()
    );
}

#[test]
fn a_closed_rectangle_is_its_outer_less_its_inner_under_each_join() {
    let area = region(0, 0, 16, 16);
    let path = [
        Segment::Move((4.0, 4.0)),
        Segment::Line((12.0, 4.0)),
        Segment::Line((12.0, 12.0)),
        Segment::Line((4.0, 12.0)),
        Segment::Close,
    ];
    let inner = rect(5.0, 5.0, 11.0, 11.0);
    let miter = stroked(&path, &pen(2.0, Join::Miter, Cap::Butt), area);
    let expected = filled(&[&rect(3.0, 3.0, 13.0, 13.0), &inner], Rule::EvenOdd, area);
    assert_alike(&miter, &expected, 0);
    let bevel = stroked(&path, &pen(2.0, Join::Bevel, Cap::Butt), area);
    let cut = [
        (4.0, 3.0),
        (12.0, 3.0),
        (13.0, 4.0),
        (13.0, 12.0),
        (12.0, 13.0),
        (4.0, 13.0),
        (3.0, 12.0),
        (3.0, 4.0),
    ];
    assert_alike(&bevel, &filled(&[&cut, &inner], Rule::EvenOdd, area), 0);
    let round = stroked(&path, &pen(2.0, Join::Round, Cap::Butt), area);
    let expected = 100.0 - 36.0 - 4.0 * (1.0 - PI / 4.0);
    assert!((round.area() - expected).abs() < 0.1, "{}", round.area());
}

#[test]
fn dashes_fall_where_svg_puts_them_and_restart_with_each_subpath() {
    let area = region(0, 0, 24, 24);
    let dashed = |dashes: &'static [f32], offset: f64, path: &[Segment]| {
        let stroke = Stroke {
            dashes,
            dash_offset: offset,
            ..pen(2.0, Join::Miter, Cap::Butt)
        };
        stroked(path, &stroke, area)
    };
    let along = |y: f64, spans: &[(f64, f64)]| -> Vec<[(f64, f64); 4]> {
        spans
            .iter()
            .map(|&(from, to)| rect(2.0 + from, y - 1.0, 2.0 + to, y + 1.0))
            .collect()
    };
    let expect = |rects: Vec<[(f64, f64); 4]>| {
        let polygons: Vec<&[(f64, f64)]> = rects.iter().map(|r| &r[..]).collect();
        filled(&polygons, Rule::NonZero, area)
    };
    let one = line((2.0, 5.0), (22.0, 5.0));
    // Offset 1 into [3, 2]: two units of the first dash are left.
    let canvas = dashed(&[3.0, 2.0], 1.0, &one);
    let spans = [
        (0.0, 2.0),
        (4.0, 7.0),
        (9.0, 12.0),
        (14.0, 17.0),
        (19.0, 20.0),
    ];
    assert_alike(&canvas, &expect(along(5.0, &spans)), 0);
    // A negative offset is the sum less it: 4, one unit into the gap.
    let canvas = dashed(&[3.0, 2.0], -1.0, &one);
    let spans = [(1.0, 4.0), (6.0, 9.0), (11.0, 14.0), (16.0, 19.0)];
    assert_alike(&canvas, &expect(along(5.0, &spans)), 0);
    // An odd count repeats: [3] is [3, 3].
    let canvas = dashed(&[3.0], 0.0, &one);
    let spans = [(0.0, 3.0), (6.0, 9.0), (12.0, 15.0), (18.0, 20.0)];
    assert_alike(&canvas, &expect(along(5.0, &spans)), 0);
    // All zero is solid.
    let canvas = dashed(&[0.0, 0.0], 0.0, &one);
    assert_alike(&canvas, &expect(along(5.0, &[(0.0, 20.0)])), 0);
    // Each subpath starts the pattern again: the first, 18 long, ends
    // 4 into it, and the second starts at 1 still.
    let two = [
        Segment::Move((2.0, 5.0)),
        Segment::Line((20.0, 5.0)),
        Segment::Move((2.0, 15.0)),
        Segment::Line((22.0, 15.0)),
    ];
    let canvas = dashed(&[3.0, 2.0], 1.0, &two);
    let mut rects = along(5.0, &[(0.0, 2.0), (4.0, 7.0), (9.0, 12.0), (14.0, 17.0)]);
    let spans = [
        (0.0, 2.0),
        (4.0, 7.0),
        (9.0, 12.0),
        (14.0, 17.0),
        (19.0, 20.0),
    ];
    rects.extend(along(15.0, &spans));
    assert_alike(&canvas, &expect(rects), 0);
}

#[test]
fn a_closed_subpaths_last_dash_joins_its_first_across_the_start() {
    let area = region(0, 0, 16, 16);
    let square = [
        Segment::Move((4.0, 4.0)),
        Segment::Line((12.0, 4.0)),
        Segment::Line((12.0, 12.0)),
        Segment::Line((4.0, 12.0)),
        Segment::Close,
    ];
    // Offset 2 into [5, 3] over the 32 units: dashes 0-3, 6-11, 14-19,
    // 22-27 and 30-32, the last running into the first. Axis-aligned
    // with miter corners, every dash covers twice its length.
    let stroke = Stroke {
        dashes: &[5.0, 3.0],
        dash_offset: 2.0,
        ..pen(2.0, Join::Miter, Cap::Butt)
    };
    let canvas = stroked(&square, &stroke, area);
    assert_eq!(canvas.area(), 2.0 * 20.0);
    // The corner square past the start's miter is covered.
    assert_eq!(canvas.get(3, 3), 255);
    // Open, the two ends are butt, and the corner is not.
    let open = stroked(&square[..4], &stroke, area);
    assert_eq!(open.get(3, 3), 0);
}

#[test]
fn a_non_uniform_map_strokes_with_an_elliptical_pen() {
    let wide = Affine {
        a: 3.0,
        ..Affine::IDENTITY
    };
    let area = region(0, 0, 24, 16);
    let (canvas, stroked, _) = stroke_by(
        &line((4.0, 2.0), (4.0, 14.0)),
        &wide,
        &pen(2.0, Join::Miter, Cap::Butt),
        area,
    );
    assert_eq!(stroked, Ok(()));
    assert_alike(
        &canvas,
        &filled(&[&rect(9.0, 2.0, 15.0, 14.0)], Rule::NonZero, area),
        0,
    );
    // A skewed map: the user rectangle, mapped.
    let skew = Affine {
        a: 1.5,
        b: 0.25,
        c: 0.5,
        d: 1.0,
        e: 1.0,
        f: 0.5,
    };
    let (from, to) = ((2.0, 3.0), (10.0, 9.0));
    let n = (-0.6, 0.8);
    let place = |(x, y): (f64, f64)| (1.5 * x + 0.5 * y + 1.0, 0.25 * x + y + 0.5);
    let corners = [
        place((from.0 + n.0, from.1 + n.1)),
        place((to.0 + n.0, to.1 + n.1)),
        place((to.0 - n.0, to.1 - n.1)),
        place((from.0 - n.0, from.1 - n.1)),
    ];
    let (canvas, stroked, _) = stroke_by(
        &line((2.0, 3.0), (10.0, 9.0)),
        &skew,
        &pen(2.0, Join::Miter, Cap::Butt),
        area,
    );
    assert_eq!(stroked, Ok(()));
    assert_alike(&canvas, &filled(&[&corners], Rule::NonZero, area), 1);
    // Round caps eight times larger keep to the device tolerance.
    let large = Affine {
        a: 8.0,
        d: 8.0,
        ..Affine::IDENTITY
    };
    let area = region(0, 0, 24, 24);
    let (canvas, stroked, _) = stroke_by(
        &line((1.0, 1.0), (1.5, 1.0)),
        &large,
        &pen(2.0, Join::Miter, Cap::Round),
        area,
    );
    assert_eq!(stroked, Ok(()));
    let expected = 4.0 * 16.0 + PI * 64.0;
    assert!((canvas.area() - expected).abs() < 0.6, "{}", canvas.area());
}

#[test]
fn a_cusp_is_swept_round_as_the_pen_passes_it() {
    // Out along y = 8 to x = 11 and back: the flattened turn at the tip
    // is joined round, so the tip is a half disc.
    let area = region(0, 0, 16, 16);
    let path = [
        Segment::Move((2.0, 8.0)),
        Segment::Cubic((14.0, 8.0), (14.0, 8.0), (2.0, 8.0)),
    ];
    let canvas = stroked(&path, &pen(4.0, Join::Miter, Cap::Butt), area);
    let expected = 9.0 * 4.0 + PI * 2.0;
    assert!((canvas.area() - expected).abs() < 0.5, "{}", canvas.area());
    // Its rows wholly inside the pen are full.
    for x in 2..10 {
        assert_eq!((canvas.get(x, 6), canvas.get(x, 9)), (255, 255), "{x}");
    }
}

#[test]
fn a_hostile_dash_pattern_is_refused_for_its_work_and_skipped_off_the_region() {
    // A wide pen's dashes are cut along all of its margin, each charged:
    // a third of a pixel apart along 280,000 pixels of it, refused.
    let wide = Stroke {
        dashes: &[0.2, 0.2],
        ..pen(1e5, Join::Miter, Cap::Butt)
    };
    let area = region(0, 0, 16, 16);
    let mut work = Work::new(1 << 20);
    let stroked = Rasterizer::new().stroke(
        &UNLIMITED,
        line((-1e6, 8.0), (1e6, 8.0)),
        &Affine::IDENTITY,
        &wide,
        area,
        &mut work,
        &mut Nothing,
    );
    assert_eq!(stroked, Err(FillError::Work));
    // Far off it, the pattern moves on in one step: a billion units of
    // line before the region strokes it as the offset they make does,
    // 10^9 mod 7 = 6, one unit before the next dash.
    let dashes = |offset: f64| Stroke {
        dashes: &[3.0, 4.0],
        dash_offset: offset,
        ..pen(1.0, Join::Miter, Cap::Butt)
    };
    let area = region(0, 0, 16, 4);
    let far = [
        Segment::Move((-1e9, 2.0)),
        Segment::Line((0.0, 2.0)),
        Segment::Line((16.0, 2.0)),
    ];
    let (prefixed, result, long) = stroke_by(&far, &Affine::IDENTITY, &dashes(0.0), area);
    assert_eq!(result, Ok(()));
    let near = line((0.0, 2.0), (16.0, 2.0));
    let (direct, result, short) = stroke_by(&near, &Affine::IDENTITY, &dashes(6.0), area);
    assert_eq!(result, Ok(()));
    assert_alike(&prefixed, &direct, 0);
    let spans = [(1.0, 4.0), (8.0, 11.0), (15.0, 16.0)];
    let rects: Vec<[(f64, f64); 4]> = spans
        .iter()
        .map(|&(from, to)| rect(from, 1.5, to, 2.5))
        .collect();
    let polygons: Vec<&[(f64, f64)]> = rects.iter().map(|r| &r[..]).collect();
    assert_alike(&direct, &filled(&polygons, Rule::NonZero, area), 0);
    // Only the dashes within the margin before the region cost more.
    assert!(long - short < 200, "{long} {short}");
    // And a line through the region from far above and below it cuts
    // dashes near it alone.
    let (_, result, spent) = stroke_by(
        &line((8.0, -1e9), (8.0, 1e9)),
        &Affine::IDENTITY,
        &dashes(0.0),
        area,
    );
    assert_eq!(result, Ok(()));
    assert!(spent < 2_000, "{spent}");
}

#[test]
fn a_huge_width_is_drawn_near_the_region_alone() {
    // A pen of a billion units, round-capped: every cell is covered, for
    // under 500 units of work (82 as made).
    let area = region(0, 0, 16, 16);
    let (canvas, stroked, spent) = stroke_by(
        &line((8.0, 8.0), (8.5, 8.0)),
        &Affine::IDENTITY,
        &pen(1e9, Join::Round, Cap::Round),
        area,
    );
    assert_eq!(stroked, Ok(()));
    assert!(canvas.alpha.iter().all(|&a| a == 255));
    assert!(spent < 500, "{spent}");
    // And a round join of one at the region's edge.
    let path = [
        Segment::Move((-1e9, 8.0)),
        Segment::Line((-5e8, 8.0)),
        Segment::Line((-5e8, -1e9)),
    ];
    let (_, stroked, spent) = stroke_by(
        &path,
        &Affine::IDENTITY,
        &pen(1e9, Join::Round, Cap::Round),
        area,
    );
    assert_eq!(stroked, Ok(()));
    assert!(spent < 500, "{spent}");
}

#[test]
fn a_butt_line_spends_its_work_exactly() {
    // On cells half a pixel each way: two segments, 3 units each, and a
    // turn to the line, 1; four edges, 8 units each; the two butt caps, each across four fine rows (4 + 2, the
    // sides along rows charging nothing); four fine rows of the cells
    // from 4 to the one past 20 (18 + 1 apiece); and two pixel rows of
    // the pixels from 2 to 10 (9 + 1 apiece).
    let (canvas, stroked, butt) = stroke_by(
        &line((2.0, 4.0), (10.0, 4.0)),
        &Affine::IDENTITY,
        &pen(2.0, Join::Miter, Cap::Butt),
        region(0, 0, 16, 16),
    );
    assert_eq!(stroked, Ok(()));
    assert_eq!(canvas.area(), 16.0);
    assert_eq!(butt, 2 * 3 + 1 + 4 * 8 + 2 * 6 + 4 * 19 + 2 * 10);
    // Dashed [2, 2]: the segments and turn, and the line clipped, a
    // unit; five steps of the pattern, each a unit (dash, gap,
    // dash, gap, and the dash begun at the end, butt and so not drawn);
    // eight edges of 8; four caps of 6; four fine rows from 4 to the one past
    // 16 (14 + 1 apiece); two pixel rows from 2 to 8 (7 + 1 apiece).
    let dashed = Stroke {
        dashes: &[2.0, 2.0],
        ..pen(2.0, Join::Miter, Cap::Butt)
    };
    let (canvas, stroked, spent) = stroke_by(
        &line((2.0, 4.0), (10.0, 4.0)),
        &Affine::IDENTITY,
        &dashed,
        region(0, 0, 16, 16),
    );
    assert_eq!(stroked, Ok(()));
    assert_eq!(canvas.area(), 8.0);
    assert_eq!(spent, 2 * 3 + 1 + 1 + 5 + 8 * 8 + 4 * 6 + 4 * 15 + 2 * 8);
    // A round cap's pieces each cost 3 units as they are halved, and
    // its edges 8 as any edge.
    let (_, stroked, spent) = stroke_by(
        &line((4.0, 4.0), (10.0, 4.0)),
        &Affine::IDENTITY,
        &pen(4.0, Join::Miter, Cap::Round),
        region(0, 0, 16, 16),
    );
    assert_eq!(stroked, Ok(()));
    assert_eq!(spent, ROUND_CAPPED_WORK);
    // The butt line one unit short, refused.
    let mut work = Work::new(butt - 1);
    let refused = Rasterizer::new().stroke(
        &UNLIMITED,
        line((2.0, 4.0), (10.0, 4.0)),
        &Affine::IDENTITY,
        &pen(2.0, Join::Miter, Cap::Butt),
        region(0, 0, 16, 16),
        &mut work,
        &mut Nothing,
    );
    assert_eq!(refused, Err(FillError::Work));
}

/// The round-capped line's work, as made: pinned so a cap's halvings and
/// edges stay charged.
const ROUND_CAPPED_WORK: u64 = 759;

#[test]
fn strokes_refused_or_finished_leave_the_scratch_clean_between_fills() {
    let area = region(0, 0, 16, 16);
    let path = vee();
    let round = pen(3.0, Join::Round, Cap::Round);
    let (fresh, result, spent) = stroke_by(&path, &Affine::IDENTITY, &round, area);
    assert_eq!(result, Ok(()));
    let mut rasterizer = Rasterizer::new();
    // Refused at its last row, its cells written and not resolved; then
    // in full.
    for budget in [spent - 1, DEFAULT_FILL_WORK] {
        let mut canvas = Canvas::new(area);
        let mut work = Work::new(budget);
        let result = rasterizer.stroke(
            &UNLIMITED,
            path.iter().copied(),
            &Affine::IDENTITY,
            &round,
            area,
            &mut work,
            &mut canvas,
        );
        if budget == DEFAULT_FILL_WORK {
            assert_eq!(result, Ok(()));
            assert_alike(&canvas, &fresh, 0);
        } else {
            assert_eq!(result, Err(FillError::Work));
        }
        let mut canvas = Canvas::new(area);
        let mut work = Work::new(DEFAULT_FILL_WORK);
        let square = rect(2.0, 2.0, 6.0, 6.0);
        let polygon = [
            Segment::Move((2.0, 2.0)),
            Segment::Line((6.0, 2.0)),
            Segment::Line((6.0, 6.0)),
            Segment::Line((2.0, 6.0)),
        ];
        rasterizer
            .fill(
                &UNLIMITED,
                polygon,
                &Affine::IDENTITY,
                Rule::NonZero,
                area,
                &mut work,
                &mut canvas,
            )
            .unwrap();
        assert_alike(&canvas, &filled(&[&square], Rule::NonZero, area), 0);
    }
}

#[test]
fn coincident_points_and_zero_length_segments_change_nothing() {
    let area = region(0, 0, 16, 16);
    let plain = [
        Segment::Move((2.0, 8.0)),
        Segment::Line((10.0, 8.0)),
        Segment::Line((10.0, 13.0)),
    ];
    let repeated = [
        Segment::Move((2.0, 8.0)),
        Segment::Line((2.0, 8.0)),
        Segment::Line((10.0, 8.0)),
        Segment::Line((10.0, 8.0)),
        Segment::Cubic((10.0, 8.0), (10.0, 8.0), (10.0, 8.0)),
        Segment::Quad((10.0, 8.0), (10.0, 8.0)),
        Segment::Line((10.0, 13.0)),
    ];
    for join in [Join::Miter, Join::Round, Join::Bevel] {
        let stroke = pen(2.0, join, Cap::Square);
        assert_alike(
            &stroked(&repeated, &stroke, area),
            &stroked(&plain, &stroke, area),
            0,
        );
    }
}

#[test]
fn a_mirror_strokes_the_mirror_image_and_a_crossing_covers_its_union() {
    let area = region(0, 0, 16, 16);
    let stroke = pen(2.0, Join::Round, Cap::Round);
    let canvas = stroked(&vee(), &stroke, area);
    let mirror = Affine {
        a: -1.0,
        e: 16.0,
        ..Affine::IDENTITY
    };
    let (mirrored, result, _) = stroke_by(&vee(), &mirror, &stroke, area);
    assert_eq!(result, Ok(()));
    for y in 0..16 {
        for x in 0..16 {
            assert!(canvas.get(x, y).abs_diff(mirrored.get(15 - x, y)) <= 1);
        }
    }
    // A bow tie: where its sides cross, the cells are covered, not
    // cancelled.
    let bow = [
        Segment::Move((2.0, 2.0)),
        Segment::Line((14.0, 14.0)),
        Segment::Line((14.0, 2.0)),
        Segment::Line((2.0, 14.0)),
        Segment::Close,
    ];
    let canvas = stroked(&bow, &pen(2.0, Join::Miter, Cap::Butt), area);
    assert_eq!((canvas.get(7, 7), canvas.get(8, 8)), (255, 255));
    assert_eq!(canvas.get(8, 3), 0);
}

#[test]
fn a_stroke_past_the_edge_bound_is_refused_and_lets_its_room_go() {
    // Back and forth in one cell: each turn a reversal, beveled.
    let mut path = vec![Segment::Move((0.2, 0.2))];
    for i in 0..400_000u32 {
        path.push(Segment::Line(if i.is_multiple_of(2) {
            (0.8, 0.8)
        } else {
            (0.2, 0.2)
        }));
    }
    let mut rasterizer = Rasterizer::new();
    let mut work = Work::new(DEFAULT_FILL_WORK);
    let stroked = rasterizer.stroke(
        &UNLIMITED,
        path,
        &Affine::IDENTITY,
        &pen(0.1, Join::Bevel, Cap::Butt),
        region(0, 0, 4, 4),
        &mut work,
        &mut Nothing,
    );
    assert_eq!(stroked, Err(FillError::Edges));
    assert!(rasterizer.held_bytes() < 1 << 20);
}

#[test]
fn a_pen_not_finite_or_negative_is_refused() {
    let area = region(0, 0, 16, 16);
    let path = line((2.0, 8.0), (10.0, 8.0));
    let base = pen(2.0, Join::Miter, Cap::Butt);
    let refused = [
        Stroke {
            width: -1.0,
            ..base
        },
        Stroke {
            width: f64::NAN,
            ..base
        },
        Stroke {
            miter_limit: 0.5,
            ..base
        },
        Stroke {
            miter_limit: f64::INFINITY,
            ..base
        },
        Stroke {
            dashes: &[1.0, -1.0],
            ..base
        },
        Stroke {
            dashes: &[1.0, f32::INFINITY],
            ..base
        },
        Stroke {
            dash_offset: f64::NAN,
            ..base
        },
    ];
    for stroke in refused {
        let (_, result, _) = stroke_by(&path, &Affine::IDENTITY, &stroke, area);
        assert_eq!(result, Err(FillError::Size), "{stroke:?}");
    }
    let (_, result, _) = stroke_by(
        &[Segment::Move((1.0, 1.0)), Segment::Line((f32::NAN, 2.0))],
        &Affine::IDENTITY,
        &base,
        area,
    );
    assert_eq!(result, Err(FillError::Size));
    // No width is nothing.
    let none = stroked(&path, &Stroke { width: 0.0, ..base }, area);
    assert_eq!(none.area(), 0.0);
}

/// Each cell's share inside `inside`, at device points, from 16 by 16
/// samples.
fn sampled(area: Region, inside: impl Fn(f64, f64) -> bool) -> Vec<f64> {
    let mut cells = vec![];
    for y in area.top..area.bottom {
        for x in area.left..area.right {
            let mut count = 0;
            for sy in 0..16 {
                for sx in 0..16 {
                    let (px, py) = (
                        f64::from(x) + (f64::from(sx) + 0.5) / 16.0,
                        f64::from(y) + (f64::from(sy) + 0.5) / 16.0,
                    );
                    if inside(px, py) {
                        count += 1;
                    }
                }
            }
            cells.push(f64::from(count) / 256.0);
        }
    }
    cells
}

/// The cells more than a fifth off the oracle, and the area short of it
/// and past it.
fn against(canvas: &Canvas, oracle: &[f64]) -> (usize, f64, f64) {
    let (mut off, mut short, mut past) = (0, 0.0, 0.0);
    for (&a, &o) in canvas.alpha.iter().zip(oracle) {
        let error = f64::from(a) / 255.0 - o;
        if error.abs() > 0.2 {
            off += 1;
        }
        if error < 0.0 {
            short -= error;
        } else {
            past += error;
        }
    }
    (off, short, past)
}

/// The pen's normals swept along a cubic, butt at both ends, at device
/// points: inside where some normal, a half width either side of the
/// curve, reaches; from 4 by 4 samples a cell.
fn swept(points: [(f64, f64); 4], half: f64, area: Region) -> Vec<f64> {
    let [p0, p1, p2, p3] = points;
    let steps = 2048;
    let at = |t: f64| {
        let u = 1.0 - t;
        let (a, b, c, d) = (u * u * u, 3.0 * u * u * t, 3.0 * u * t * t, t * t * t);
        let point = (
            a * p0.0 + b * p1.0 + c * p2.0 + d * p3.0,
            a * p0.1 + b * p1.1 + c * p2.1 + d * p3.1,
        );
        let (a, b, c) = (3.0 * u * u, 6.0 * u * t, 3.0 * t * t);
        let along = (
            a * (p1.0 - p0.0) + b * (p2.0 - p1.0) + c * (p3.0 - p2.0),
            a * (p1.1 - p0.1) + b * (p2.1 - p1.1) + c * (p3.1 - p2.1),
        );
        (point, along)
    };
    let samples: Vec<_> = (0..=steps)
        .map(|i| at(f64::from(i) / f64::from(steps)))
        .collect();
    let mut cells = vec![];
    for y in area.top..area.bottom {
        for x in area.left..area.right {
            let mut count = 0;
            for sy in 0..4 {
                for sx in 0..4 {
                    let p = (
                        f64::from(x) + (f64::from(sx) + 0.5) / 4.0,
                        f64::from(y) + (f64::from(sy) + 0.5) / 4.0,
                    );
                    let foot =
                        |(q, d): ((f64, f64), (f64, f64))| (p.0 - q.0) * d.0 + (p.1 - q.1) * d.1;
                    let reached = samples.windows(2).any(|pair| {
                        let (f, g) = (foot(pair[0]), foot(pair[1]));
                        if f.signum() == g.signum() && f != 0.0 {
                            return false;
                        }
                        let s = if f == g { 0.0 } else { f / (f - g) };
                        let (a, b) = (pair[0].0, pair[1].0);
                        let q = (a.0 + (b.0 - a.0) * s, a.1 + (b.1 - a.1) * s);
                        (p.0 - q.0).hypot(p.1 - q.1) <= half
                    });
                    if reached {
                        count += 1;
                    }
                }
            }
            cells.push(f64::from(count) / 16.0);
        }
    }
    cells
}

const K: f32 = 0.552_284_8;

/// A circle of four cubics, counterclockwise with y down from (cx + r,
/// cy), closed.
fn circle(cx: f32, cy: f32, r: f32) -> Vec<Segment> {
    let k = K * r;
    vec![
        Segment::Move((cx + r, cy)),
        Segment::Cubic((cx + r, cy + k), (cx + k, cy + r), (cx, cy + r)),
        Segment::Cubic((cx - k, cy + r), (cx - r, cy + k), (cx - r, cy)),
        Segment::Cubic((cx - r, cy - k), (cx - k, cy - r), (cx, cy - r)),
        Segment::Cubic((cx + k, cy - r), (cx + r, cy - k), (cx + r, cy)),
        Segment::Close,
    ]
}

/// A half circle of radius 1 about the origin, from (1, 0) through
/// (0, 1) to (-1, 0).
fn half_circle() -> Vec<Segment> {
    vec![
        Segment::Move((1.0, 0.0)),
        Segment::Cubic((1.0, K), (K, 1.0), (0.0, 1.0)),
        Segment::Cubic((-K, 1.0), (-1.0, K), (-1.0, 0.0)),
    ]
}

#[test]
fn a_curve_tighter_than_the_pen_is_swept_solid_on_both_sides() {
    // A pen of width 10 along a half circle of radius 1, four times
    // larger: each normal reaches 4 past the centre, so the sweep is the
    // half disc of radius 6 on the curve's side and that of radius 4 on
    // the other (the sweep of the normals in closed form).
    let map = Affine {
        a: 4.0,
        d: 4.0,
        e: 32.0,
        f: 32.0,
        ..Affine::IDENTITY
    };
    let area = region(0, 0, 64, 64);
    let user = |x: f64, y: f64| ((x - 32.0) / 4.0, (y - 32.0) / 4.0);
    let (canvas, result, _) = stroke_by(
        &half_circle(),
        &map,
        &pen(10.0, Join::Miter, Cap::Butt),
        area,
    );
    assert_eq!(result, Ok(()));
    let oracle = sampled(area, |x, y| {
        let (x, y) = user(x, y);
        let d = x.hypot(y);
        (y >= 0.0 && d <= 6.0) || (y <= 0.0 && d <= 4.0)
    });
    let (off, short, past) = against(&canvas, &oracle);
    assert!(
        off == 0 && short < 2.0 && past < 4.0,
        "{off} {short} {past}"
    );
    // An S: the half circle, then one about (-2, 0) the other way.
    let mut s = half_circle();
    s.extend([
        Segment::Cubic((-1.0, -K), (-2.0 + K, -1.0), (-2.0, -1.0)),
        Segment::Cubic((-2.0 - K, -1.0), (-3.0, -K), (-3.0, 0.0)),
    ]);
    let map = Affine {
        e: 36.0,
        f: 28.0,
        ..map
    };
    let area = region(0, 0, 64, 56);
    let (canvas, result, _) = stroke_by(&s, &map, &pen(10.0, Join::Miter, Cap::Butt), area);
    assert_eq!(result, Ok(()));
    let oracle = sampled(area, |x, y| {
        let (x, y) = ((x - 36.0) / 4.0, (y - 28.0) / 4.0);
        let (d, e) = (x.hypot(y), (x + 2.0).hypot(y));
        (y >= 0.0 && d <= 6.0)
            || (y <= 0.0 && d <= 4.0)
            || (y <= 0.0 && e <= 6.0)
            || (y >= 0.0 && e <= 4.0)
    });
    let (off, short, past) = against(&canvas, &oracle);
    assert!(
        off == 0 && short < 3.0 && past < 6.0,
        "{off} {short} {past}"
    );
    // A dash from 0.8 to 2.3 along the half circle: solid within, both
    // sides, and nothing past it; its butt ends are across the chord of
    // the step they fall in, so the cells near them are not compared.
    let map = Affine {
        e: 32.0,
        f: 32.0,
        ..map
    };
    let area = region(0, 0, 64, 64);
    let dash = Stroke {
        dashes: &[1.5, 100.0],
        dash_offset: -0.8,
        ..pen(10.0, Join::Miter, Cap::Butt)
    };
    let (canvas, result, _) = stroke_by(&half_circle(), &map, &dash, area);
    assert_eq!(result, Ok(()));
    let within = |grow: f64| {
        move |x: f64, y: f64| {
            let (x, y) = user(x, y);
            let (d, angle) = (x.hypot(y), y.atan2(x));
            let (from, to) = (0.8 - grow, 2.3 + grow);
            let near = (from..=to).contains(&angle) && d <= 6.0 + grow;
            let far = (from - PI..=to - PI).contains(&angle) && d <= 4.0 + grow;
            near || far
        }
    };
    let (inner, outer) = (sampled(area, within(-0.15)), sampled(area, within(0.15)));
    for (i, &a) in canvas.alpha.iter().enumerate() {
        let (x, y) = (i as i32 % 64, i as i32 / 64);
        if inner[i] == 1.0 {
            assert!(a >= 250, "{x},{y}: {a}");
        }
        if outer[i] == 0.0 {
            assert!(a <= 2, "{x},{y}: {a}");
        }
    }
}

#[test]
fn overlapping_pieces_are_folded_on_fine_cells_not_summed() {
    // A ring: the circle of radius 10 about (16.3, 16.7) at width 4. Its
    // inner edge, where the pieces overlap, is within a fiftieth on the
    // mean and an eighth at most of the area inside it.
    let (cx, cy) = (16.3, 16.7);
    let area = region(0, 0, 33, 33);
    let canvas = stroked(
        &circle(cx as f32, cy as f32, 10.0),
        &pen(4.0, Join::Miter, Cap::Butt),
        area,
    );
    let oracle = sampled(area, |x, y| ((x - cx).hypot(y - cy) - 10.0).abs() <= 2.0);
    let (mut sum, mut count, mut most) = (0.0, 0, 0.0f64);
    for (i, (&a, &o)) in canvas.alpha.iter().zip(&oracle).enumerate() {
        let (x, y) = (
            f64::from(i as i32 % 33) + 0.5,
            f64::from(i as i32 / 33) + 0.5,
        );
        let d = (x - cx).hypot(y - cy);
        let error = f64::from(a) / 255.0 - o;
        if (d - 8.0).abs() < 0.75 {
            sum += error;
            count += 1;
            most = most.max(error.abs());
        }
        if (d - 12.0).abs() < 0.75 {
            assert!(error.abs() < 1.0 / 16.0, "{x},{y}: {error}");
        }
    }
    let mean = sum / f64::from(count);
    assert!(mean.abs() <= 0.02 && most <= 0.125, "{mean} {most}");
    // A line traced out and back covers its cells as once.
    let area = region(0, 0, 16, 16);
    let thin = pen(1.0, Join::Miter, Cap::Butt);
    let across = [
        Segment::Move((2.0, 8.0)),
        Segment::Line((14.0, 8.0)),
        Segment::Close,
    ];
    let down = [
        Segment::Move((8.0, 2.0)),
        Segment::Line((8.0, 14.0)),
        Segment::Close,
    ];
    let (across, down) = (stroked(&across, &thin, area), stroked(&down, &thin, area));
    for at in 4..12 {
        for alpha in [
            across.get(at, 7),
            across.get(at, 8),
            down.get(7, at),
            down.get(8, at),
        ] {
            assert!(alpha.abs_diff(128) <= 1, "{at}: {alpha}");
        }
    }
    // A ring of radius 4 and width 4 leaves its hole of radius 2 open,
    // within a tenth of its area.
    let (cx, cy) = (8.3, 8.6);
    let canvas = stroked(
        &circle(cx as f32, cy as f32, 4.0),
        &pen(4.0, Join::Miter, Cap::Butt),
        area,
    );
    let oracle = sampled(area, |x, y| ((x - cx).hypot(y - cy) - 4.0).abs() <= 2.0);
    let open = |coverage: &dyn Fn(usize) -> f64| -> f64 {
        (0..256)
            .filter(|&i| {
                let (x, y) = (
                    f64::from(i as i32 % 16) + 0.5,
                    f64::from(i as i32 / 16) + 0.5,
                );
                (x - cx).hypot(y - cy) < 3.0
            })
            .map(|i| 1.0 - coverage(i))
            .sum()
    };
    let hole = open(&|i| f64::from(canvas.alpha[i]) / 255.0);
    let expected = open(&|i| oracle[i]);
    assert!(
        (hole - expected).abs() <= expected / 10.0,
        "{hole} {expected}"
    );
}

/// Every cell of each tile as the whole region has it.
fn assert_tiled(
    path: &[Segment],
    map: &Affine,
    stroke: &Stroke<'_>,
    whole: Region,
    tiles: &[Region],
    within: u8,
) {
    let (all, result, _) = stroke_by(path, map, stroke, whole);
    assert_eq!(result, Ok(()));
    for &tile in tiles {
        let (part, result, _) = stroke_by(path, map, stroke, tile);
        assert_eq!(result, Ok(()));
        for y in tile.top..tile.bottom {
            for x in tile.left..tile.right {
                let a = part.get(x - tile.left, y - tile.top);
                let b = all.get(x - whole.left, y - whole.top);
                assert!(
                    a.abs_diff(b) <= within,
                    "{x},{y}: {a} against {b} in {tile:?}"
                );
            }
        }
    }
}

#[test]
fn a_stroke_is_the_same_whole_and_in_tiles() {
    // Curves, joins and dashes across 16-pixel tiles.
    let path = [
        Segment::Move((3.0, 40.0)),
        Segment::Cubic((10.0, -20.0), (30.0, 70.0), (45.0, 8.0)),
        Segment::Line((20.0, 20.0)),
        Segment::Quad((5.0, 30.0), (30.0, 45.0)),
    ];
    let whole = region(0, 0, 48, 48);
    let mut tiles = vec![];
    for ty in 0..3 {
        for tx in 0..3 {
            tiles.push(region(tx * 16, ty * 16, tx * 16 + 16, ty * 16 + 16));
        }
    }
    assert_tiled(
        &path,
        &Affine::IDENTITY,
        &pen(3.0, Join::Round, Cap::Round),
        whole,
        &tiles,
        2,
    );
    let dashed = Stroke {
        dashes: &[5.0, 3.0],
        ..pen(3.0, Join::Miter, Cap::Square)
    };
    assert_tiled(&path, &Affine::IDENTITY, &dashed, whole, &tiles, 2);
    let tile = [region(0, 0, 16, 16)];
    // A flat curve 2 above the tile reaches 2 into it under a pen of 8:
    // within the margin, it is not its chord.
    let flat = [
        Segment::Move((-4.0, -3.0)),
        Segment::Cubic((5.0, -2.0), (11.0, -2.0), (20.0, -3.0)),
    ];
    assert_tiled(
        &flat,
        &Affine::IDENTITY,
        &pen(8.0, Join::Miter, Cap::Butt),
        region(-8, -16, 24, 16),
        &tile,
        2,
    );
    // A dash starting 7.5 left of the tile, its line at 45 degrees: its
    // square cap's corner reaches √2 half widths back, into the tile.
    let diagonal = Stroke {
        dashes: &[10.0, 27.577_164],
        dash_offset: 10.0,
        ..pen(12.0, Join::Miter, Cap::Square)
    };
    let back = line((12.0, 20.0), (-88.0, -80.0));
    assert_tiled(
        &back,
        &Affine::IDENTITY,
        &diagonal,
        region(-32, -32, 16, 32),
        &tile,
        2,
    );
    let (canvas, _, _) = stroke_by(&back, &Affine::IDENTITY, &diagonal, tile[0]);
    assert!(canvas.get(0, 0) > 0);
    // The same under a map that squeezes y twentyfold: its stretch is
    // its x's alone, and the corner still √2 half widths along x.
    let squeezed = Affine {
        d: 0.05,
        f: 8.0,
        ..Affine::IDENTITY
    };
    assert_tiled(
        &back,
        &squeezed,
        &diagonal,
        region(-32, -32, 16, 32),
        &tile,
        2,
    );
    let (canvas, _, _) = stroke_by(&back, &squeezed, &diagonal, tile[0]);
    assert!(canvas.get(0, 8) > 0);
    // A curve culled outside the tile still ends along its tangent: the
    // miter after it reaches into the tile.
    let hooked = [
        Segment::Move((-10.0, -10.0)),
        Segment::Cubic((-4.0, -10.0), (8.0, -10.0), (8.0, -4.0)),
        Segment::Line((10.0, -9.0)),
    ];
    let sharp = Stroke {
        miter_limit: 10.0,
        ..pen(2.0, Join::Miter, Cap::Butt)
    };
    assert_tiled(
        &hooked,
        &Affine::IDENTITY,
        &sharp,
        region(-16, -16, 16, 16),
        &tile,
        2,
    );
    let (canvas, _, _) = stroke_by(&hooked, &Affine::IDENTITY, &sharp, tile[0]);
    assert!(canvas.area() > 0.05, "{}", canvas.area());
    // A culled curve moves the dashes on by its length.
    let dashes = Stroke {
        dashes: &[3.0, 2.0],
        ..pen(2.0, Join::Miter, Cap::Butt)
    };
    let before = [
        Segment::Move((-20.0, -10.0)),
        Segment::Cubic((-10.0, -20.0), (0.0, -20.0), (4.0, -6.0)),
        Segment::Line((4.0, 14.0)),
    ];
    assert_tiled(
        &before,
        &Affine::IDENTITY,
        &dashes,
        region(-32, -32, 16, 16),
        &tile,
        2,
    );
    // Lines through the tile from far outside it, out and back: the
    // pattern moves past the part outside it before and after.
    let mut through = vec![
        Segment::Move((-30.0, 8.0)),
        Segment::Line((40.0, 8.0)),
        Segment::Line((40.0, 12.0)),
        Segment::Line((-30.0, 12.0)),
    ];
    for k in 0..5u8 {
        let (start, y) = (-30.0 - 1.3 * f32::from(k), 1.0 + 3.0 * f32::from(k));
        through.extend(line((start, y), (30.0 + 0.7 * f32::from(k), y)));
        through.extend(line((30.0 + 1.1 * f32::from(k), y + 1.5), (start, y + 1.5)));
    }
    for cap in [Cap::Butt, Cap::Square] {
        let stroke = Stroke {
            dashes: &[3.0, 2.0],
            ..pen(1.0, Join::Miter, cap)
        };
        assert_tiled(
            &through,
            &Affine::IDENTITY,
            &stroke,
            region(-48, -8, 48, 24),
            &tile,
            2,
        );
    }
}

#[test]
fn a_dash_ending_on_a_vertex_ends_there_and_one_starting_there_takes_the_next_direction() {
    let area = region(0, 0, 16, 16);
    let square = [
        Segment::Move((4.0, 4.0)),
        Segment::Line((12.0, 4.0)),
        Segment::Line((12.0, 12.0)),
        Segment::Line((4.0, 12.0)),
        Segment::Close,
    ];
    // [8, 8] round a square of side 8: the first and third sides, with
    // no corner.
    let eights = Stroke {
        dashes: &[8.0, 8.0],
        ..pen(2.0, Join::Miter, Cap::Butt)
    };
    let canvas = stroked(&square, &eights, area);
    assert_eq!(canvas.area(), 32.0);
    assert_eq!(canvas.get(12, 3), 0);
    // A dash the vee's first segment long: butt at the vertex, no miter.
    let first = Stroke {
        dashes: &[8.0, 100.0],
        ..pen(2.0, Join::Miter, Cap::Butt)
    };
    assert_eq!(stroked(&vee(), &first, area).area(), 16.0);
    // A dash starting at the vertex: square-capped along the second.
    let second = Stroke {
        dashes: &[2.0, 9.0],
        dash_offset: 3.0,
        ..pen(2.0, Join::Miter, Cap::Square)
    };
    let alone = line((10.0, 8.0), (8.8, 9.6));
    assert_alike(
        &stroked(&vee(), &second, area),
        &stroked(&alone, &pen(2.0, Join::Miter, Cap::Square), area),
        1,
    );
}

#[test]
fn a_quad_is_its_lifted_cubic_and_a_curve_starts_with_the_join() {
    let area = region(0, 0, 16, 16);
    let quad = [
        Segment::Move((2.0, 2.0)),
        Segment::Quad((8.0, 14.0), (14.0, 2.0)),
    ];
    let cubic = [
        Segment::Move((2.0, 2.0)),
        Segment::Cubic((6.0, 10.0), (10.0, 10.0), (14.0, 2.0)),
    ];
    let stroke = pen(2.0, Join::Miter, Cap::Butt);
    assert_alike(
        &stroked(&quad, &stroke, area),
        &stroked(&cubic, &stroke, area),
        0,
    );
    // The vee with its second segment a straight cubic: the miter is the
    // same.
    let curved = [
        Segment::Move((2.0, 8.0)),
        Segment::Line((10.0, 8.0)),
        Segment::Cubic((8.5, 10.0), (8.5, 10.0), (7.0, 12.0)),
    ];
    let stroke = pen(2.0, Join::Miter, Cap::Butt);
    assert_alike(
        &stroked(&curved, &stroke, area),
        &stroked(&vee(), &stroke, area),
        1,
    );
}

#[test]
fn a_curve_ends_along_its_tangent_where_it_hooks() {
    // The curve turns down within its last steps: its butt end is across
    // its end tangent, the pen swept round to it.
    let points = [(2.0, 8.0), (8.0, 8.0), (14.0, 7.75), (14.0, 8.0)];
    let path = [
        Segment::Move((2.0, 8.0)),
        Segment::Cubic((8.0, 8.0), (14.0, 7.75), (14.0, 8.0)),
    ];
    let area = region(0, 0, 20, 16);
    let canvas = stroked(&path, &pen(6.0, Join::Miter, Cap::Butt), area);
    // The last step's rectangle ends across its chord, not the tangent:
    // its corner past the end is the stroke's error here.
    let (off, short, past) = against(&canvas, &swept(points, 3.0, area));
    assert!(
        off <= 3 && short < 1.0 && past < 2.0,
        "{off} {short} {past}"
    );
}

#[test]
fn a_curve_halved_at_its_cusp_is_swept_round_there() {
    // The cusp test's curve sixteen times larger, around its tip alone:
    // halved for its size, at its cusp, the halves sweep round.
    let map = Affine {
        a: 16.0,
        d: 16.0,
        ..Affine::IDENTITY
    };
    let path = [
        Segment::Move((2.0, 8.0)),
        Segment::Cubic((14.0, 8.0), (14.0, 8.0), (2.0, 8.0)),
    ];
    let area = region(168, 120, 184, 136);
    let (canvas, result, _) = stroke_by(&path, &map, &pen(0.5, Join::Miter, Cap::Butt), area);
    assert_eq!(result, Ok(()));
    let expected = 8.0 * 8.0 + PI * 16.0 / 2.0;
    assert!((canvas.area() - expected).abs() < 0.5, "{}", canvas.area());
}

#[test]
fn a_curve_far_larger_than_the_region_keeps_to_the_tolerance_within_it() {
    // A quarter circle of radius ten million pixels: halved, its steps a
    // thirty-second of a pixel from it; drawn whole, 4096 steps would
    // stray a sixth. Within the region it is straight, its tangent's.
    let scale = 1e6;
    let points = [
        (10.0, 0.0),
        (10.0, f64::from(5.522_848f32)),
        (f64::from(5.522_848f32), 10.0),
        (0.0, 10.0),
    ];
    let path = [
        Segment::Move((10.0, 0.0)),
        Segment::Cubic((10.0, 5.522_848), (5.522_848, 10.0), (0.0, 10.0)),
    ];
    let t: f64 = 1.0 / 3.0;
    let u = 1.0 - t;
    let [p0, p1, p2, p3] = points;
    let (a, b, c, d) = (u * u * u, 3.0 * u * u * t, 3.0 * u * t * t, t * t * t);
    let at = (
        a * p0.0 + b * p1.0 + c * p2.0 + d * p3.0,
        a * p0.1 + b * p1.1 + c * p2.1 + d * p3.1,
    );
    let (a, b, c) = (3.0 * u * u, 6.0 * u * t, 3.0 * t * t);
    let along = (
        a * (p1.0 - p0.0) + b * (p2.0 - p1.0) + c * (p3.0 - p2.0),
        a * (p1.1 - p0.1) + b * (p2.1 - p1.1) + c * (p3.1 - p2.1),
    );
    let length = along.0.hypot(along.1);
    let (tx, ty) = (along.0 / length, along.1 / length);
    let map = Affine {
        a: scale,
        d: scale,
        e: 8.0 - scale * at.0,
        f: 8.0 - scale * at.1,
        ..Affine::IDENTITY
    };
    let area = region(0, 0, 16, 16);
    let (canvas, result, spent) = stroke_by(&path, &map, &pen(4e-6, Join::Miter, Cap::Butt), area);
    assert_eq!(result, Ok(()));
    let (nx, ny) = (-ty * 2.0, tx * 2.0);
    let band = [
        (8.0 - 40.0 * tx + nx, 8.0 - 40.0 * ty + ny),
        (8.0 + 40.0 * tx + nx, 8.0 + 40.0 * ty + ny),
        (8.0 + 40.0 * tx - nx, 8.0 + 40.0 * ty - ny),
        (8.0 - 40.0 * tx - nx, 8.0 - 40.0 * ty - ny),
    ];
    assert_alike(&canvas, &filled(&[&band], Rule::NonZero, area), 10);
    assert!(spent < 20_000, "{spent}");
}

#[test]
fn zero_length_dashes_are_dots_and_an_offset_on_a_dash_end_starts_with_one() {
    let area = region(0, 0, 16, 16);
    // [0, 4] along the vee: square dots at 0, 4 and 8 (the vertex, along
    // the first segment) and at 12 (along the second), 4 each.
    let dots = Stroke {
        dashes: &[0.0, 4.0],
        ..pen(2.0, Join::Miter, Cap::Square)
    };
    let canvas = stroked(&vee(), &dots, area);
    assert!((canvas.area() - 16.0).abs() < 0.05, "{}", canvas.area());
    assert_eq!((canvas.get(9, 7), canvas.get(10, 8)), (255, 255));
    // Offset 3 into [3, 2] is the first dash's end: a dot there, then
    // the dashes from 2 to 5 and 7 to 10, and a dot at 12, the end, all
    // square-capped into one run from 1 to 15.
    let offset = Stroke {
        dashes: &[3.0, 2.0],
        dash_offset: 3.0,
        ..pen(2.0, Join::Miter, Cap::Square)
    };
    let canvas = stroked(&line((2.0, 8.0), (14.0, 8.0)), &offset, area);
    let expected = filled(&[&rect(1.0, 7.0, 15.0, 9.0)], Rule::NonZero, area);
    assert_alike(&canvas, &expected, 0);
    // A zero-length subpath is a dot where the pattern starts in a dash
    // alone.
    let point = [Segment::Move((8.0, 8.0)), Segment::Close];
    for (offset, area_drawn) in [(0.0, 4.0), (3.0, 0.0)] {
        let stroke = Stroke {
            dashes: &[2.0, 2.0],
            dash_offset: offset,
            ..pen(2.0, Join::Miter, Cap::Square)
        };
        assert_eq!(
            stroked(&point, &stroke, area).area(),
            area_drawn,
            "{offset}"
        );
    }
}

#[test]
fn a_drawing_command_after_a_close_starts_a_subpath_at_its_start() {
    let area = region(0, 0, 16, 16);
    let after = [
        Segment::Move((4.0, 4.0)),
        Segment::Line((12.0, 4.0)),
        Segment::Line((12.0, 12.0)),
        Segment::Close,
        Segment::Line((4.0, 12.0)),
    ];
    let moved = [
        Segment::Move((4.0, 4.0)),
        Segment::Line((12.0, 4.0)),
        Segment::Line((12.0, 12.0)),
        Segment::Close,
        Segment::Move((4.0, 4.0)),
        Segment::Line((4.0, 12.0)),
    ];
    let stroke = pen(2.0, Join::Miter, Cap::Butt);
    assert_alike(
        &stroked(&after, &stroke, area),
        &stroked(&moved, &stroke, area),
        0,
    );
}

#[test]
fn a_short_segment_turns_about_its_vertex() {
    // The vee's second segment 1.25 long under pens of 4 and 2: the
    // inner sides meet 4 and 2 from the vertex, past its end, so the
    // inner side pivots through the vertex; the stroke is the union of
    // the two rectangles and the bevel, drawn either way along it.
    let path = [
        Segment::Move((2.0, 8.0)),
        Segment::Line((10.0, 8.0)),
        Segment::Line((9.25, 9.0)),
    ];
    let reversed = [
        Segment::Move((9.25, 9.0)),
        Segment::Line((10.0, 8.0)),
        Segment::Line((2.0, 8.0)),
    ];
    let area = region(0, 0, 16, 16);
    let in_convex = |points: &[(f64, f64)], (x, y): (f64, f64)| {
        (0..points.len()).all(|i| {
            let (a, b) = (points[i], points[(i + 1) % points.len()]);
            (b.0 - a.0) * (y - a.1) - (b.1 - a.1) * (x - a.0) >= 0.0
        })
    };
    let either = |shape: &[(f64, f64)], point| {
        let reversed: Vec<_> = shape.iter().rev().copied().collect();
        in_convex(shape, point) || in_convex(&reversed, point)
    };
    let (n, p, q) = ((-0.8, -0.6), (10.0, 8.0), (9.25, 9.0));
    for h in [2.0, 1.0] {
        let second = [
            (p.0 + h * n.0, p.1 + h * n.1),
            (q.0 + h * n.0, q.1 + h * n.1),
            (q.0 - h * n.0, q.1 - h * n.1),
            (p.0 - h * n.0, p.1 - h * n.1),
        ];
        let first = rect(2.0, 8.0 - h, 10.0, 8.0 + h);
        let bevel = [p, (10.0, 8.0 - h), (p.0 - h * n.0, p.1 - h * n.1)];
        let oracle = sampled(area, |x, y| {
            either(&first, (x, y)) || either(&second, (x, y)) || either(&bevel, (x, y))
        });
        for way in [&path, &reversed] {
            let canvas = stroked(way, &pen(2.0 * h, Join::Bevel, Cap::Butt), area);
            let (off, short, past) = against(&canvas, &oracle);
            assert!(
                off == 0 && short < 0.1 && past < 0.1,
                "{h}: {off} {short} {past}"
            );
        }
    }
    // A dash ending 1.25 into the vee's second segment is that stroke:
    // under a pen of 2 too, its inner sides meet 2 along the segment,
    // past the dash's end, so it pivots.
    let dash = Stroke {
        dashes: &[9.25, 100.0],
        ..pen(2.0, Join::Bevel, Cap::Butt)
    };
    assert_alike(
        &stroked(&vee(), &dash, area),
        &stroked(&path, &pen(2.0, Join::Bevel, Cap::Butt), area),
        0,
    );
    // A hairpin: its middle segment 2 long, under a pen of 3 whose inner
    // sides meet 1.5 from each of its turns, so the two overlaps taken
    // out cross. The stroke is solid from 2 to 13.5.
    let hairpin = [
        Segment::Move((2.0, 4.0)),
        Segment::Line((12.0, 4.0)),
        Segment::Line((12.0, 6.0)),
        Segment::Line((2.0, 6.0)),
    ];
    let expected = filled(&[&rect(2.0, 2.5, 13.5, 7.5)], Rule::NonZero, area);
    assert_alike(
        &stroked(&hairpin, &pen(3.0, Join::Miter, Cap::Butt), area),
        &expected,
        1,
    );
}

#[test]
fn a_miter_exactly_at_its_limit_is_a_miter() {
    // From (1, 0) to (0.28, 0.96): 1 / sin(θ / 2) is 1.25 exactly, and
    // 1.25² (1 + 0.28) rounds to 2.
    let area = region(0, 0, 16, 16);
    let path = [
        Segment::Move((2.0, 8.0)),
        Segment::Line((10.0, 8.0)),
        Segment::Line((11.75, 14.0)),
    ];
    let with = |limit| {
        let stroke = Stroke {
            miter_limit: limit,
            ..pen(2.0, Join::Miter, Cap::Butt)
        };
        stroked(&path, &stroke, area)
    };
    let bevel = stroked(&path, &pen(2.0, Join::Bevel, Cap::Butt), area);
    assert_alike(&with(1.249_999), &bevel, 0);
    // The tip's triangle: tan(φ / 2) less sin(φ / 2) cos(φ / 2), φ the
    // turn, 0.75 - 0.48.
    let tip = with(1.25).area() - bevel.area();
    assert!((tip - 0.27).abs() < 0.03, "{tip}");
}

#[test]
fn a_pen_stretched_one_way_keeps_its_arcs_to_the_tolerance() {
    // Eight times taller than wide: round caps are half ellipses of 1 by
    // 8 pixels.
    let tall = Affine {
        d: 8.0,
        ..Affine::IDENTITY
    };
    let area = region(0, 0, 16, 32);
    let (canvas, result, _) = stroke_by(
        &line((4.0, 2.0), (12.0, 2.0)),
        &tall,
        &pen(2.0, Join::Miter, Cap::Round),
        area,
    );
    assert_eq!(result, Ok(()));
    let expected = 8.0 * 16.0 + PI * 8.0;
    assert!((canvas.area() - expected).abs() < 0.6, "{}", canvas.area());
}

#[test]
fn a_square_dot_before_any_segment_takes_the_direction_of_the_next() {
    // SVG 2 paths §9.4: no segment before the dot, so the first after
    // it, along (1, 1).
    let path = [
        Segment::Move((8.0, 8.0)),
        Segment::Line((8.0, 8.0)),
        Segment::Move((20.0, 2.0)),
        Segment::Line((26.0, 8.0)),
    ];
    let area = region(0, 0, 32, 16);
    let canvas = stroked(&path, &pen(4.0, Join::Miter, Cap::Square), area);
    let r = 2.0 * std::f64::consts::SQRT_2;
    let diamond = [
        (8.0, 8.0 - r),
        (8.0 + r, 8.0),
        (8.0, 8.0 + r),
        (8.0 - r, 8.0),
    ];
    let expected = filled(&[&diamond], Rule::NonZero, area);
    for y in 3..14 {
        for x in 3..14 {
            assert!(
                canvas.get(x, y).abs_diff(expected.get(x, y)) <= 1,
                "{x},{y}"
            );
        }
    }
}

#[test]
fn a_dash_pattern_finer_than_a_quarter_pixel_is_drawn_at_its_average() {
    let area = region(0, 0, 64, 64);
    // A thousand square-capped dashes a pixel: their caps join them, so
    // the line is its solid stroke, nothing past it.
    let fine = Stroke {
        dashes: &[1e-4, 1e-4],
        ..pen(30.0, Join::Miter, Cap::Square)
    };
    let path = line((25.0, 32.0), (38.0, 32.0));
    let solid = stroked(&path, &pen(30.0, Join::Miter, Cap::Square), area);
    assert_alike(&stroked(&path, &fine, area), &solid, 0);
    // Butt dashes a quarter on: a quarter of the coverage.
    let area = region(0, 0, 16, 16);
    let quarter = Stroke {
        dashes: &[1e-3, 3e-3],
        ..pen(2.0, Join::Miter, Cap::Butt)
    };
    let canvas = stroked(&line((2.0, 8.0), (14.0, 8.0)), &quarter, area);
    assert_eq!(
        (canvas.get(5, 7), canvas.get(5, 8), canvas.get(5, 9)),
        (64, 64, 0)
    );
    // Round caps a width apart and less close their gaps: solid.
    let round = Stroke {
        cap: Cap::Round,
        ..quarter
    };
    assert_alike(
        &stroked(&line((2.0, 8.0), (14.0, 8.0)), &round, area),
        &stroked(
            &line((2.0, 8.0), (14.0, 8.0)),
            &pen(2.0, Join::Miter, Cap::Round),
            area,
        ),
        0,
    );
    // The period is measured in pixels: [0.1, 0.1] is 0.2 of one under
    // no map, drawn at half, and 0.4 under a map of 2, dashed.
    let tenths = Stroke {
        dashes: &[0.1, 0.1],
        ..pen(2.0, Join::Miter, Cap::Butt)
    };
    let canvas = stroked(&line((2.0, 8.0), (14.0, 8.0)), &tenths, area);
    assert!((2..14).all(|x| canvas.get(x, 7) == 128));
    let double = Affine {
        a: 2.0,
        d: 2.0,
        ..Affine::IDENTITY
    };
    let (canvas, result, _) = stroke_by(&line((1.0, 4.0), (7.0, 4.0)), &double, &tenths, area);
    assert_eq!(result, Ok(()));
    assert!((2..14).any(|x| canvas.get(x, 7).abs_diff(128) > 4));
}

#[test]
fn the_finest_period_is_a_quarter_pixel_along_the_maps_greatest_stretch() {
    // A pattern drawn at its average costs what its solid stroke does;
    // one cut costs a unit and more a dash.
    let area = region(0, 0, 16, 16);
    let spent = |path: &[Segment], dashes: &'static [f32], map: &Affine| {
        let stroke = Stroke {
            dashes,
            ..pen(2.0, Join::Miter, Cap::Butt)
        };
        let (_, result, spent) = stroke_by(path, map, &stroke, area);
        assert_eq!(result, Ok(()));
        spent
    };
    let path = line((2.0, 8.0), (14.0, 8.0));
    let solid = spent(&path, &[], &Affine::IDENTITY);
    assert_eq!(spent(&path, &[0.1245, 0.1245], &Affine::IDENTITY), solid);
    assert!(spent(&path, &[0.125, 0.125], &Affine::IDENTITY) > solid + 96);
    // Turned an eighth and doubled, about the region's middle: its
    // greatest stretch is 2, though its Frobenius norm is 2√2.
    let r = std::f64::consts::SQRT_2;
    let turned = Affine {
        a: r,
        b: r,
        c: -r,
        d: r,
        e: 8.0,
        f: 8.0,
    };
    let path = line((-3.0, 0.0), (3.0, 0.0));
    let solid = spent(&path, &[], &turned);
    assert_eq!(spent(&path, &[0.06, 0.06], &turned), solid);
    assert!(spent(&path, &[0.0625, 0.0625], &turned) > solid + 96);
}

#[test]
fn a_fine_pattern_is_drawn_at_its_duty_in_every_span_and_run() {
    let area = region(0, 0, 16, 16);
    // Round caps lengthen a dash by π/4 of the width: [0.02, 0.22] under
    // a pen of 0.2 covers (0.02 + 0.05π) / 0.24 of the line.
    let hairline = line((2.0, 8.25), (14.0, 8.25));
    let solid = stroked(&hairline, &pen(0.2, Join::Miter, Cap::Round), area);
    let round = Stroke {
        dashes: &[0.02, 0.22],
        ..pen(0.2, Join::Miter, Cap::Round)
    };
    let fine = stroked(&hairline, &round, area);
    let duty = (f64::from(0.02f32) + PI * 0.2 / 4.0) / f64::from(0.02f32 + 0.22f32);
    for x in 4..12 {
        let want = (f32::from(solid.get(x, 8)) * duty as f32).round() as u8;
        assert!(solid.get(x, 8) > 40, "{x}");
        assert_eq!(fine.get(x, 8), want, "{x}");
    }
    // Past the region's right edge a row's winding is reported as a
    // solid run: at the duty too.
    let quarter = Stroke {
        dashes: &[1e-3, 3e-3],
        ..pen(4.0, Join::Miter, Cap::Butt)
    };
    let canvas = stroked(&line((2.0, 8.0), (100.0, 8.0)), &quarter, area);
    for y in 6..10 {
        assert!((3..16).all(|x| canvas.get(x, y) == 64), "row {y}");
    }
}

#[test]
fn a_round_cap_whose_arc_alone_dips_into_the_region_is_drawn() {
    // The cap's disc of 12 about (8, -10) reaches 2 rows in, though its
    // pieces' chords lie above the region: their tips do not.
    let area = region(0, 0, 16, 16);
    let path = [Segment::Move((8.0, -10.0)), Segment::Line((8.01, -9.99))];
    let canvas = stroked(&path, &pen(24.0, Join::Miter, Cap::Round), area);
    let oracle = sampled(area, |x, y| (x - 8.0).hypot(y + 10.0) <= 12.0);
    let (off, short, past) = against(&canvas, &oracle);
    assert!(
        off == 0 && short < 0.25 && past < 0.25,
        "{off} {short} {past}"
    );
    assert!(canvas.area() > 10.0, "{}", canvas.area());
}

#[test]
fn a_stroke_holds_eight_fine_rows_of_twice_the_regions_width() {
    // Four pixel rows of fine cells two a pixel each way, a column past
    // each side; or as few as the region has.
    for (rows, held) in [(64, 8), (3, 6)] {
        let mut rasterizer = Rasterizer::new();
        let mut work = Work::new(DEFAULT_FILL_WORK);
        rasterizer
            .stroke(
                &UNLIMITED,
                line((2.0, 1.0), (90.0, 1.0)),
                &Affine::IDENTITY,
                &pen(2.0, Join::Miter, Cap::Butt),
                region(0, 0, 100, rows),
                &mut work,
                &mut Nothing,
            )
            .unwrap();
        assert_eq!(rasterizer.band_cells(), held * (2 * 100 + 2), "{rows}");
    }
}

#[test]
fn a_dashed_line_off_the_region_is_charged_its_pattern_steps() {
    // Above the region, [1, 2, 3, 4]: a moveto and a line, 3 units each;
    // the turn to it, its clip and its skip, 1 each; once it passes its
    // first entry, 3 for the pattern's remainder taken and a unit for
    // each entry passed past the next; and four edges of 8, the line's
    // two sides and the butt caps of its dash, moved to its end.
    let area = region(0, 0, 16, 16);
    let dashed = Stroke {
        dashes: &[1.0, 2.0, 3.0, 4.0],
        ..pen(1.0, Join::Miter, Cap::Butt)
    };
    // 1.5 ends in the first gap; 6.5 in the second, past two entries.
    for (to, passed) in [(0.5, 0), (1.5, 3), (6.5, 3 + 2)] {
        let (_, result, spent) = stroke_by(
            &line((0.0, -50.0), (to, -50.0)),
            &Affine::IDENTITY,
            &dashed,
            area,
        );
        assert_eq!(result, Ok(()));
        assert_eq!(spent, 2 * 3 + 3 + passed + 4 * 8, "{to}");
    }
    // Square dots held for a direction, a unit each besides their
    // moveto and close; placed, each two caps of three edges.
    let held = |dots: usize| {
        let mut path = vec![];
        for _ in 0..dots {
            path.extend([Segment::Move((3.0, -50.0)), Segment::Close]);
        }
        path.extend([Segment::Move((0.0, -80.0)), Segment::Line((9.0, -80.0))]);
        let (_, result, spent) = stroke_by(
            &path,
            &Affine::IDENTITY,
            &pen(1.0, Join::Miter, Cap::Square),
            area,
        );
        assert_eq!(result, Ok(()));
        spent
    };
    assert_eq!(held(2) - held(1), 2 * 3 + 1 + 6 * 8);
}

#[test]
fn a_curves_steps_are_wangs_in_pixels() {
    // In a gap of the pattern, above the region: a moveto and a
    // quadratic, 3 units each; its set-up, 10; the turns to its start,
    // its chord and its end, 1 each; its piece, 2; its skip, 1; and its
    // length flattened, a unit a step. Lifted, its second difference is
    // 2 pixels, so n = √(24 m) = 6.9 steps, rounded up to 8.
    let gap = Stroke {
        dashes: &[0.001, 1e30],
        dash_offset: 1.0,
        ..pen(1.0, Join::Miter, Cap::Butt)
    };
    let path = [
        Segment::Move((0.0, -50.0)),
        Segment::Quad((8.0, -53.0), (16.0, -50.0)),
    ];
    let (_, result, spent) = stroke_by(&path, &Affine::IDENTITY, &gap, region(0, 0, 16, 16));
    assert_eq!(result, Ok(()));
    assert_eq!(spent, 2 * 3 + 10 + 3 + 2 + 1 + 8);
}

#[test]
fn a_wide_round_cap_is_halved_to_the_tolerance_and_no_further() {
    // A pen of 60 round its two ends: its arcs' pieces, 3 units each as
    // they are halved, and their edges 8 as any edge. Pinned as made.
    let (_, stroked, spent) = stroke_by(
        &line((40.0, 40.0), (60.0, 40.0)),
        &Affine::IDENTITY,
        &pen(60.0, Join::Miter, Cap::Round),
        region(0, 0, 100, 80),
    );
    assert_eq!(stroked, Ok(()));
    assert_eq!(spent, WIDE_ROUND_CAPPED_WORK);
    // A pen of 0.16, whose quarter arcs stray 0.033 of a pixel under the
    // stretch's √2, just past the tolerance: each halved once.
    let (_, stroked, spent) = stroke_by(
        &line((4.0, 8.0), (10.0, 8.0)),
        &Affine::IDENTITY,
        &pen(0.16, Join::Miter, Cap::Round),
        region(0, 0, 16, 16),
    );
    assert_eq!(stroked, Ok(()));
    assert_eq!(spent, HAIRLINE_ROUND_CAPPED_WORK);
}

/// The wide round-capped line's work, as made.
const WIDE_ROUND_CAPPED_WORK: u64 = 23271;
/// The hairline's.
const HAIRLINE_ROUND_CAPPED_WORK: u64 = 189;

#[test]
fn a_line_traced_out_and_back_off_the_fine_rows_reads_at_most_a_quarter_more() {
    // Where its sides fall inside a fine row, both its pieces cover that
    // row's part of the fine cells, and the fold sums them up to the
    // cell: a quarter of a pixel at most in each pixel row a side
    // crosses. At 8.25, 128 and 255 where the line once is 64 and 191.
    let area = region(0, 0, 16, 16);
    let thin = pen(1.0, Join::Miter, Cap::Butt);
    for y in [8.1f32, 8.25, 8.4] {
        let once = stroked(&line((2.0, y), (14.0, y)), &thin, area);
        let traced = [
            Segment::Move((2.0, y)),
            Segment::Line((14.0, y)),
            Segment::Close,
        ];
        let twice = stroked(&traced, &thin, area);
        for x in 4..12 {
            for row in [7, 8] {
                let (a, b) = (twice.get(x, row), once.get(x, row));
                assert!(a >= b && a - b <= 64, "{y}: ({x},{row}) {a} against {b}");
            }
        }
        if y == 8.25 {
            assert_eq!((twice.get(6, 7), twice.get(6, 8)), (128, 255));
            assert_eq!((once.get(6, 7), once.get(6, 8)), (64, 191));
        }
    }
}

#[test]
fn square_dots_held_for_a_direction_are_bounded() {
    // A quarter of the edge bound's dots may wait, placed off the region
    // when a segment comes; one more is refused as the edges would be.
    let path = |dots: usize| {
        (0..dots)
            .flat_map(|_| [Segment::Move((3.0, -50.0)), Segment::Close])
            .chain([Segment::Move((0.0, -80.0)), Segment::Line((9.0, -80.0))])
    };
    let square = pen(1.0, Join::Miter, Cap::Square);
    for (dots, want) in [
        (MAX_FILL_EDGES / 4, Ok(())),
        (MAX_FILL_EDGES / 4 + 1, Err(FillError::Edges)),
    ] {
        let mut work = Work::new(DEFAULT_FILL_WORK);
        let result = Rasterizer::new().stroke(
            &UNLIMITED,
            path(dots),
            &Affine::IDENTITY,
            &square,
            region(0, 0, 16, 16),
            &mut work,
            &mut Nothing,
        );
        assert_eq!(result, want, "{dots}");
    }
}

/// A rounded rectangle from (10, 10) to (54, 42), its corners quarter
/// circles of radius 10 as cubics, clockwise with y down.
fn rounded() -> Vec<Segment> {
    let k = 10.0 * 0.552_284_8;
    vec![
        Segment::Move((20.0, 10.0)),
        Segment::Line((44.0, 10.0)),
        Segment::Cubic((44.0 + k, 10.0), (54.0, 20.0 - k), (54.0, 20.0)),
        Segment::Line((54.0, 32.0)),
        Segment::Cubic((54.0, 32.0 + k), (44.0 + k, 42.0), (44.0, 42.0)),
        Segment::Line((20.0, 42.0)),
        Segment::Cubic((20.0 - k, 42.0), (10.0, 32.0 + k), (10.0, 32.0)),
        Segment::Line((10.0, 20.0)),
        Segment::Cubic((10.0, 20.0 - k), (20.0 - k, 10.0), (20.0, 10.0)),
        Segment::Close,
    ]
}

/// How far a point is from the rounded rectangle's outline.
fn from_rounded(x: f64, y: f64) -> f64 {
    let (cx, cy) = (x.clamp(20.0, 44.0), y.clamp(20.0, 32.0));
    if (x - cx).abs() > 0.0 && (y - cy).abs() > 0.0 {
        return ((x - cx).hypot(y - cy) - 10.0).abs();
    }
    let inside = (10.0..=54.0).contains(&x) && (10.0..=42.0).contains(&y);
    let edge = (x - 10.0)
        .abs()
        .min((54.0 - x).abs())
        .min((y - 10.0).abs())
        .min((42.0 - y).abs());
    if inside {
        edge
    } else {
        (x - cx).abs().max((y - cy).abs()) - 10.0
    }
}

#[test]
fn a_smooth_join_of_a_line_and_a_curve_turns_as_a_step_does() {
    // Each line runs on into a corner's cubic along its tangent: the
    // last step of one turns to the first of the next in one, its inner
    // sides meeting, so the inner edge reads its band about the outline,
    // the closing join's too.
    let area = region(0, 0, 64, 52);
    let canvas = stroked(&rounded(), &pen(8.0, Join::Miter, Cap::Butt), area);
    let oracle = sampled(area, |x, y| from_rounded(x, y) <= 4.0);
    let (mut sum, mut count, mut most) = (0.0, 0, 0.0f64);
    for (i, (&a, &o)) in canvas.alpha.iter().zip(&oracle).enumerate() {
        let error = f64::from(a) / 255.0 - o;
        if o > 0.01 && o < 0.99 {
            sum += error;
            count += 1;
            most = most.max(error);
        }
        let (x, y) = (i as i32 % 64, i as i32 / 64);
        assert!(error > -0.07, "({x},{y}): {error}");
    }
    let mean = sum / f64::from(count);
    assert!(mean.abs() <= 0.02 && most <= 0.125, "{mean} {most}");
}

#[test]
fn a_curve_ends_across_its_last_step_read_once() {
    // A quarter circle of radius 20 at width 10, butt, against the pen's
    // normals swept along it: its last step's rectangle holds the end's
    // inner wedge, so the corner it reaches past its end reads once.
    let area = region(0, 0, 36, 36);
    let k = 20.0 * 0.552_284_8;
    let points = [(30.0, 5.3), (30.0, 5.3 + k), (10.0 + k, 25.3), (10.0, 25.3)];
    let path = [
        Segment::Move((points[0].0 as f32, points[0].1 as f32)),
        Segment::Cubic(
            (points[1].0 as f32, points[1].1 as f32),
            (points[2].0 as f32, points[2].1 as f32),
            (points[3].0 as f32, points[3].1 as f32),
        ),
    ];
    let canvas = stroked(&path, &pen(10.0, Join::Miter, Cap::Butt), area);
    let oracle = swept(points, 5.0, area);
    let over: Vec<f64> = canvas
        .alpha
        .iter()
        .zip(&oracle)
        .map(|(&a, &o)| f64::from(a) / 255.0 - o)
        .collect();
    // The corner past each end reads 0.19 over; with the wedge too, 0.38.
    let most = over.iter().copied().fold(0.0, f64::max);
    assert!(most <= 0.25, "{most}");
}

#[test]
fn a_disc_stroked_as_wide_as_its_radius_is_whole_at_its_centre() {
    // A circle of radius 10 at width 20: every step's rectangle reaches
    // past the centre, and the centre's pixel is whole whether the
    // closing turn meets or pivots (the check that picks between them
    // is not what this pins).
    let area = region(0, 0, 33, 33);
    let canvas = stroked(
        &circle(16.5, 16.5, 10.0),
        &pen(20.0, Join::Round, Cap::Butt),
        area,
    );
    for y in 6..27 {
        for x in 6..27 {
            assert_eq!(canvas.get(x, y), 255, "({x},{y})");
        }
    }
}

#[test]
fn a_last_dash_begun_on_a_curve_and_joined_to_the_first_turns_onto_its_first_step() {
    // [3, 7, 100, 1]: the gap ends exactly where the line meets the
    // curve, and the dash begun there runs on round the closed subpath
    // to join the first. It is the open path from the curve's start
    // round to the first dash's end: butt across the curve's tangent,
    // turned round from there to its first step, as far as the join
    // with the first dash at the start.
    let area = region(0, 0, 40, 40);
    let curve = Segment::Cubic((20.0, 36.0), (32.0, 12.0), (20.0, 10.0));
    let path = [
        Segment::Move((10.0, 30.0)),
        Segment::Line((20.0, 30.0)),
        curve,
        Segment::Line((10.0, 10.0)),
        Segment::Close,
    ];
    let open = [
        Segment::Move((20.0, 30.0)),
        curve,
        Segment::Line((10.0, 10.0)),
        Segment::Line((10.0, 30.0)),
        Segment::Line((13.0, 30.0)),
    ];
    let solid = pen(8.0, Join::Miter, Cap::Butt);
    let dashed = Stroke {
        dashes: &[3.0, 7.0, 100.0, 1.0],
        ..solid
    };
    let (part, whole) = (stroked(&path, &dashed, area), stroked(&open, &solid, area));
    for y in 0..40 {
        for x in 16..40 {
            let (a, b) = (part.get(x, y), whole.get(x, y));
            assert!(a.abs_diff(b) <= 1, "({x},{y}): {a} against {b}");
        }
    }
}

/// No cell of columns `from` on reads.
fn assert_clear_from(canvas: &Canvas, from: i32, what: &str) {
    for y in 0..canvas.region.bottom - canvas.region.top {
        for x in from..canvas.width() {
            assert_eq!(canvas.get(x, y), 0, "{what}: ({x},{y})");
        }
    }
}

#[test]
fn a_closing_within_the_tolerance_of_smooth_ends_along_the_first_step() {
    // The last cubic arrives at the start a little off the line's way:
    // the join, within the tolerance of none, is let go, and the outline
    // must still end along the first rectangle, or the gap between them
    // reads along the row to the region's edge.
    let path = [
        Segment::Move((30.0, 14.0)),
        Segment::Line((30.0, 34.0)),
        Segment::Cubic((30.0, 46.0), (12.0, 46.0), (12.0, 24.0)),
        Segment::Cubic((12.0, 6.0), (29.5, 4.0), (30.0, 14.0)),
        Segment::Close,
    ];
    for width in [2.0, 6.0, 12.0, 20.0] {
        let canvas = stroked(
            &path,
            &pen(width, Join::Miter, Cap::Butt),
            region(0, 0, 64, 48),
        );
        assert_clear_from(&canvas, 44, &format!("width {width}"));
    }
}

#[test]
fn a_dashed_circle_closed_a_little_off_its_tangent_is_closed() {
    // The last cubic's second control point turned 0.05 about its end:
    // the dash running on across the start ends along the first step.
    let (cx, cy, r) = (24.0f32, 24.0f32, 10.0f32);
    let mut path = circle(cx, cy, r);
    let (s, c) = 0.05f32.sin_cos();
    let k = K * r;
    path[4] = Segment::Cubic((cx + k, cy - r), (cx + r - k * s, cy - k * c), (cx + r, cy));
    for dashes in [&[20.0, 5.0][..], &[30.0, 3.0]] {
        let stroke = Stroke {
            dashes,
            ..pen(12.0, Join::Miter, Cap::Butt)
        };
        let canvas = stroked(&path, &stroke, region(0, 0, 64, 48));
        assert_clear_from(&canvas, 44, &format!("dashes {dashes:?}"));
    }
}

#[test]
fn a_hairline_closing_within_the_tolerance_is_the_same_in_tiles() {
    let path = [
        Segment::Move((26.0, 28.5)),
        Segment::Quad((25.6, 28.8), (25.2, 29.0)),
        Segment::Quad((34.0, 21.0), (26.0, 28.5)),
        Segment::Close,
    ];
    let whole = region(0, 0, 48, 48);
    let stroke = pen(1.0, Join::Miter, Cap::Butt);
    assert_tiled(
        &path,
        &Affine::IDENTITY,
        &stroke,
        whole,
        &[region(31, 0, 48, 48)],
        2,
    );
}

/// Maps for the tolerance a join is let go within: the identity, a
/// quarter, four times, a rotation, and one stretched one way and
/// pressed the other, each about (32, 32).
fn tolerance_maps() -> [Affine; 5] {
    let at = |a, b, c, d| Affine {
        a,
        b,
        c,
        d,
        e: 32.0,
        f: 32.0,
    };
    let (sin, cos) = 0.5f64.sin_cos();
    [
        at(1.0, 0.0, 0.0, 1.0),
        at(0.25, 0.0, 0.0, 0.25),
        at(4.0, 0.0, 0.0, 4.0),
        at(cos, sin, -sin, cos),
        at(3.0, 0.0, 0.0, 0.5),
    ]
}

/// A line into a quarter circle of 12 pixels leaving along +x and
/// bending toward +y, the line arriving `angle` off that way against the
/// bend, `width` pixels wide under `map`: the work it spends.
fn junction_work(map: &Affine, width: f64, angle: f64) -> u64 {
    let scale = (map.a * map.d - map.b * map.c).abs().sqrt();
    let (r, k) = (12.0 / scale, 12.0 / scale * f64::from(K));
    let point = |x: f64, y: f64| (x as f32, y as f32);
    let path = [
        Segment::Move(point(-r * angle.cos(), r * angle.sin())),
        Segment::Line((0.0, 0.0)),
        Segment::Cubic(point(k, 0.0), point(r, r - k), point(r, r)),
    ];
    let stroke = pen(width / scale, Join::Miter, Cap::Butt);
    let (_, result, spent) = stroke_by(&path, map, &stroke, region(-32, -32, 96, 96));
    assert_eq!(result, Ok(()));
    spent
}

#[test]
fn a_join_is_let_go_within_a_thirty_second_of_a_pixel_under_the_stretch() {
    // A join of a line into a curve turned within 1 - cos θ = 1 / (32 h
    // F), h the half width and F the map's Frobenius norm (its stretch,
    // between its greatest and √2 times it), is let go: the curve's
    // first step turns from the line in one corner. Past it the join is
    // made, and the step turns from the tangent in another, its edges
    // 38 to 92 units more. A hundredth either side of the threshold
    // moves the rest by under 5.
    for map in tolerance_maps() {
        let frobenius = map.a.hypot(map.b).hypot(map.c.hypot(map.d));
        let scale = (map.a * map.d - map.b * map.c).abs().sqrt();
        for width in [2.0, 10.0] {
            let threshold = 1.0 / (32.0 * width / scale / 2.0 * frobenius);
            let at = |kink: f64| junction_work(&map, width, (1.0 - kink * threshold).acos());
            let (within, past) = (at(0.99), at(1.01));
            assert!(past >= within + 24, "{map:?} at {width}: {within} {past}");
        }
    }
}

#[test]
fn a_line_turned_back_within_the_tolerance_from_a_curves_end_turns_once() {
    // The line after a quarter circle turns back 1e-4 toward its last
    // step, inside the turn from that step to the end's tangent: one
    // corner, from the step to the line, as when it turns 1e-4 on past
    // the tangent, not one forward to the tangent and another back.
    let k = 12.0 * K;
    let path = |rise: f32| {
        [
            Segment::Move((20.0, 20.0)),
            Segment::Cubic((20.0, 20.0 + k), (32.0 - k, 32.0), (32.0, 32.0)),
            Segment::Line((44.0, 32.0 + rise)),
        ]
    };
    let area = region(0, 0, 64, 64);
    for width in [2.0, 8.0, 14.0] {
        let stroke = pen(width, Join::Miter, Cap::Butt);
        let (on, _, past) = stroke_by(&path(-12e-4), &Affine::IDENTITY, &stroke, area);
        let (back, _, turned) = stroke_by(&path(12e-4), &Affine::IDENTITY, &stroke, area);
        assert!(turned.abs_diff(past) < 24, "width {width}: {turned} {past}");
        assert_alike(&back, &on, 1);
    }
}

/// A zigzag of `edges` edges down the region and back, none of them
/// horizontal, all within it: a fill makes one edge of each.
fn zigzag(edges: usize) -> Vec<Segment> {
    let mut path = vec![Segment::Move((1.0, 0.5))];
    let step = 60.0 / (edges as f32);
    for i in 1..edges {
        let x = if i % 2 == 0 { 1.0 } else { 15.0 };
        path.push(Segment::Line((x, 0.5 + step * i as f32)));
    }
    path.push(Segment::Close);
    path
}

#[test]
fn a_rasterizer_keeps_at_most_the_edges_its_caller_sets() {
    // The default is the fill bound; a caller's limit is taken up to it.
    assert_eq!(Rasterizer::new().edge_limit(), MAX_FILL_EDGES);
    let over = Rasterizer::new().with_edge_limit(MAX_FILL_EDGES + 1);
    assert_eq!(over.edge_limit(), MAX_FILL_EDGES);
    // 999 edges and the closing one: within a limit of 1000, one past
    // 999, by fill and by stroke (a stroke of the same path makes more).
    let path = zigzag(1000);
    for (limit, want) in [(1000, Ok(())), (999, Err(FillError::Edges))] {
        let mut work = Work::new(DEFAULT_FILL_WORK);
        let filled = Rasterizer::new().with_edge_limit(limit).fill(
            &UNLIMITED,
            path.iter().copied(),
            &Affine::IDENTITY,
            Rule::NonZero,
            region(0, 0, 16, 64),
            &mut work,
            &mut Nothing,
        );
        assert_eq!(filled, want, "{limit}");
    }
    let mut work = Work::new(DEFAULT_FILL_WORK);
    let stroked = Rasterizer::new().with_edge_limit(1000).stroke(
        &UNLIMITED,
        path.iter().copied(),
        &Affine::IDENTITY,
        &pen(0.5, Join::Bevel, Cap::Butt),
        region(0, 0, 16, 64),
        &mut work,
        &mut Nothing,
    );
    assert_eq!(stroked, Err(FillError::Edges));
    // Square dots held for a direction: a quarter of the limit.
    let dots = |dots: usize| {
        (0..dots)
            .flat_map(|_| [Segment::Move((3.0, -50.0)), Segment::Close])
            .chain([Segment::Move((0.0, -80.0)), Segment::Line((9.0, -80.0))])
    };
    for (count, want) in [(250, Ok(())), (251, Err(FillError::Edges))] {
        let mut work = Work::new(DEFAULT_FILL_WORK);
        let result = Rasterizer::new().with_edge_limit(1000).stroke(
            &UNLIMITED,
            dots(count),
            &Affine::IDENTITY,
            &pen(1.0, Join::Miter, Cap::Square),
            region(0, 0, 16, 16),
            &mut work,
            &mut Nothing,
        );
        assert_eq!(result, want, "{count}");
    }
}

#[test]
fn a_rasterizers_scratch_stays_within_its_bound() {
    // Under a limit whose room is kept between fills, the room a fill and
    // a stroke at the limit left is within the bound for their width.
    let mut rasterizer = Rasterizer::new().with_edge_limit(4096);
    let path = zigzag(4096);
    for width in [16, 300, 8192] {
        let area = region(0, 0, width, 64);
        let mut work = Work::new(DEFAULT_FILL_WORK);
        let filled = rasterizer.fill(
            &UNLIMITED,
            path.iter().copied(),
            &Affine::IDENTITY,
            Rule::NonZero,
            area,
            &mut work,
            &mut Nothing,
        );
        assert_eq!(filled, Ok(()));
        let bound = rasterizer.scratch_bound(width as usize);
        assert!(rasterizer.held_bytes() <= bound, "{width}");
        let mut work = Work::new(DEFAULT_FILL_WORK);
        let _ = rasterizer.stroke(
            &UNLIMITED,
            path.iter().copied(),
            &Affine::IDENTITY,
            &pen(0.5, Join::Bevel, Cap::Butt),
            area,
            &mut work,
            &mut Nothing,
        );
        assert!(rasterizer.held_bytes() <= bound, "{width}");
    }
}

#[test]
fn a_rasterizers_scratch_reaches_its_bound_exactly() {
    // Every part at its most, each kept after its cover, at a limit that
    // is not a power of two: a stroke of a quarter of the limit in square
    // dots held off the region, within a clip short of its right side
    // (the dots' room, a stroke's column sums and row, its fine bands'
    // starts and its rises beside the clip over the tallest region), then
    // a fill of the limit's edges starting band after band and all live
    // to the bottom, over the widest region (the edges, both band
    // indices, the bands' growing set and a fill's band of cells). The
    // bound is then what is held, to the byte.
    let mut rasterizer = Rasterizer::new().with_edge_limit(3000);
    let dots = (0..750)
        .flat_map(|_| [Segment::Move((3.0, -50.0)), Segment::Close])
        .chain([Segment::Move((0.0, -80.0)), Segment::Line((9.0, -80.0))]);
    let mut work = Work::new(DEFAULT_FILL_WORK);
    let clip = ClipRect {
        left: 0.0,
        top: 0.0,
        right: 8191.5,
        bottom: 8192.0,
    };
    let stroked = rasterizer.stroke_within(
        &UNLIMITED,
        dots,
        &Affine::IDENTITY,
        &pen(1.0, Join::Miter, Cap::Square),
        region(0, 0, 8192, 8192),
        Some(clip),
        &mut work,
        &mut Nothing,
    );
    assert_eq!(stroked, Ok(()));
    // Teeth from the bottom up to a row that falls band by band.
    let mut saw = vec![Segment::Move((0.0, 160.0))];
    for i in 1..3000 {
        let top = (i / 2 * 150 / 1500) as f32 + 0.5;
        saw.push(Segment::Line((
            2.0 * i as f32,
            if i % 2 == 0 { 160.0 } else { top },
        )));
    }
    saw.push(Segment::Close);
    let mut work = Work::new(DEFAULT_FILL_WORK);
    let filled = rasterizer.fill(
        &UNLIMITED,
        saw,
        &Affine::IDENTITY,
        Rule::NonZero,
        region(0, 0, 8192, 160),
        &mut work,
        &mut Nothing,
    );
    assert_eq!(filled, Ok(()));
    // What is held is every part at its most; the bound adds the room a
    // part holds while it moves, here the band of cells' but one cell.
    let moving = (16 * (8192 + 2) - 1) * 4;
    assert_eq!(
        rasterizer.held_bytes() + moving,
        rasterizer.scratch_bound(8192)
    );
    // At 64 Ki edges over 8192 pixels: 1.5 MiB of edges and 0.5 MiB of
    // indices, 256 KiB of held dots, half a mebibyte of band, the rows
    // touched, the row, the column sums, the starts and 64 KiB of rises
    // beside a clip; and while the edges make their last doubling, the
    // half they leave, 768 KiB.
    let bound = Rasterizer::new()
        .with_edge_limit(1 << 16)
        .scratch_bound(8192);
    let held = 65_536 * 24
        + 2 * 65_536 * 4
        + 16_384 * 16
        + 16 * 8194 * 4
        + 16 * 16
        + 8192 * 5
        + 2049 * 8
        + 16_384 * 4;
    assert_eq!(bound, held + 32_768 * 24);
}

#[test]
fn a_rasterizer_keeps_room_for_4096_held_dots_and_lets_more_go() {
    // Square dots held off the region and then given a direction: room
    // for 4096 (a power of two) is kept after the stroke; room for 4097,
    // grown to 8192, is let go.
    let held = |count: usize| {
        let mut rasterizer = Rasterizer::new();
        let dots = (0..count)
            .flat_map(|_| [Segment::Move((3.0, -50.0)), Segment::Close])
            .chain([Segment::Move((0.0, -80.0)), Segment::Line((9.0, -80.0))]);
        let mut work = Work::new(DEFAULT_FILL_WORK);
        let stroked = rasterizer.stroke(
            &UNLIMITED,
            dots,
            &Affine::IDENTITY,
            &pen(1.0, Join::Miter, Cap::Square),
            region(0, 0, 16, 16),
            &mut work,
            &mut Nothing,
        );
        assert_eq!(stroked, Ok(()));
        rasterizer.held_bytes()
    };
    let none = held(0);
    assert_eq!(held(4096) - none, 4096 * 16);
    assert_eq!(held(4097), none);
}

fn stroked_within(path: &[Segment], stroke: &Stroke<'_>, area: Region, clip: ClipRect) -> Canvas {
    let mut canvas = Canvas::new(area);
    let mut work = Work::new(DEFAULT_FILL_WORK);
    let stroked = Rasterizer::new().stroke_within(
        &UNLIMITED,
        path.iter().copied(),
        &Affine::IDENTITY,
        stroke,
        area,
        Some(clip),
        &mut work,
        &mut canvas,
    );
    assert_eq!(stroked, Ok(()));
    canvas
}

#[test]
fn a_stroke_within_a_clip_is_its_area_within_it() {
    // A butt line 3.5 wide, from y = 4.25 to 7.75, past the clip both
    // ways along it, the clip's top on its edge: each cell its overlap.
    let clip = ClipRect {
        left: 3.25,
        top: 4.25,
        right: 13.7,
        bottom: 9.4,
    };
    let area = region(0, 0, 20, 12);
    let pen = pen(3.5, Join::Miter, Cap::Butt);
    let canvas = stroked_within(&line((1.0, 6.0), (30.0, 6.0)), &pen, area, clip);
    let overlap = |low: f64, from: f64, to: f64| (to.min(low + 1.0) - from.max(low)).max(0.0);
    for y in 0..12 {
        for x in 0..20 {
            let (x0, y0) = (f64::from(x), f64::from(y));
            let want = overlap(x0, 3.25, 13.7) * overlap(y0, 4.25, 7.75) * 255.0;
            let got = f64::from(canvas.alpha[(y * 20 + x) as usize]);
            assert!((got - want).abs() <= 1.0, "{x},{y}: {got} for {want}");
        }
    }
    // A ring of round curves: the oracle's annulus within the clip, and
    // nothing outside it.
    let k = 0.552_284_8f32 * 6.0;
    let ring = [
        Segment::Move((16.0, 8.0)),
        Segment::Cubic((16.0, 8.0 + k), (10.0 + k, 14.0), (10.0, 14.0)),
        Segment::Cubic((10.0 - k, 14.0), (4.0, 8.0 + k), (4.0, 8.0)),
        Segment::Cubic((4.0, 8.0 - k), (10.0 - k, 2.0), (10.0, 2.0)),
        Segment::Cubic((10.0 + k, 2.0), (16.0, 8.0 - k), (16.0, 8.0)),
        Segment::Close,
    ];
    let clip = ClipRect {
        left: 5.3,
        top: 3.6,
        right: 14.45,
        bottom: 12.2,
    };
    let area = region(0, 0, 20, 16);
    let canvas = stroked_within(&ring, &pen, area, clip);
    // The annulus sampled 16 by 16 over each cell's part within the clip,
    // by that part's area; the whole stroke against the whole annulus for
    // what td's curves and the oracle's samples leave between them.
    let annulus = |x: f64, y: f64| (4.25..=7.75).contains(&(x - 10.0).hypot(y - 8.0));
    let mut oracle = vec![];
    for y in 0..16 {
        for x in 0..20 {
            let (left, top) = (f64::from(x).max(clip.left), f64::from(y).max(clip.top));
            let right = f64::from(x + 1).min(clip.right);
            let bottom = f64::from(y + 1).min(clip.bottom);
            if left >= right || top >= bottom {
                oracle.push(0.0);
                continue;
            }
            let mut hits = 0;
            for sy in 0..16 {
                for sx in 0..16 {
                    let px = left + (right - left) * (f64::from(sx) + 0.5) / 16.0;
                    let py = top + (bottom - top) * (f64::from(sy) + 0.5) / 16.0;
                    if annulus(px, py) {
                        hits += 1;
                    }
                }
            }
            oracle.push(f64::from(hits) / 256.0 * (right - left) * (bottom - top));
        }
    }
    let (off, short, past) = against(&canvas, &oracle);
    let whole = against(&stroked(&ring, &pen, area), &sampled(area, annulus));
    assert_eq!((off, whole.0), (0, 0));
    assert!(
        short <= whole.1 && past <= whole.2,
        "{short} {past} {whole:?}"
    );
    for y in 0..16 {
        for x in 0..20 {
            let outside = !(5..15).contains(&x) || !(3..13).contains(&y);
            if outside {
                assert_eq!(canvas.alpha[(y * 20 + x) as usize], 0, "{x},{y}");
            }
        }
    }
}

/// Each cell's share inside `inside`, sampled 64 by 64 over its part
/// within `clip`, by that part's area.
fn sampled_within(area: Region, clip: ClipRect, inside: impl Fn(f64, f64) -> bool) -> Vec<f64> {
    let mut cells = vec![];
    for y in area.top..area.bottom {
        for x in area.left..area.right {
            let (left, top) = (f64::from(x).max(clip.left), f64::from(y).max(clip.top));
            let right = f64::from(x + 1).min(clip.right);
            let bottom = f64::from(y + 1).min(clip.bottom);
            if left >= right || top >= bottom {
                cells.push(0.0);
                continue;
            }
            let mut hits = 0;
            for sy in 0..64 {
                for sx in 0..64 {
                    let px = left + (right - left) * (f64::from(sx) + 0.5) / 64.0;
                    let py = top + (bottom - top) * (f64::from(sy) + 0.5) / 64.0;
                    if inside(px, py) {
                        hits += 1;
                    }
                }
            }
            cells.push(f64::from(hits) / 4096.0 * (right - left) * (bottom - top));
        }
    }
    cells
}

/// The most levels a canvas is off `truth`.
fn most_off(canvas: &Canvas, truth: &[f64]) -> f64 {
    canvas
        .alpha
        .iter()
        .zip(truth)
        .map(|(&a, &t)| (f64::from(a) - t * 255.0).abs())
        .fold(0.0, f64::max)
}

#[test]
fn a_stroke_over_itself_within_a_clip_is_folded_on_its_part_inside() {
    // A mitered square, whose corners' pieces overlap, and two lines
    // crossing, through a clip whose sides cut their overlaps: each cell
    // as the 64-by-64 truth within the clip, within 4 levels.
    let clip = ClipRect {
        left: 2.6,
        top: 2.3,
        right: 13.4,
        bottom: 12.7,
    };
    let area = region(0, 0, 16, 16);
    let square = vec![
        Segment::Move((3.0, 3.0)),
        Segment::Line((13.0, 3.0)),
        Segment::Line((13.0, 13.0)),
        Segment::Line((3.0, 13.0)),
        Segment::Close,
    ];
    let pen = pen(3.0, Join::Miter, Cap::Butt);
    let frame = |x: f64, y: f64| {
        let outer = (1.5..=14.5).contains(&x) && (1.5..=14.5).contains(&y);
        let inner = (4.5..11.5).contains(&x) && (4.5..11.5).contains(&y);
        outer && !inner
    };
    let canvas = stroked_within(&square, &pen, area, clip);
    let off = most_off(&canvas, &sampled_within(area, clip, frame));
    assert!(off <= 4.0, "square: {off}");
    // Two butt lines crossing at (8, 8), 3 wide.
    let cross = vec![
        Segment::Move((1.0, 8.0)),
        Segment::Line((15.0, 8.0)),
        Segment::Move((8.0, 1.0)),
        Segment::Line((8.0, 15.0)),
    ];
    let plus = |x: f64, y: f64| {
        ((1.0..=15.0).contains(&x) && (6.5..=9.5).contains(&y))
            || ((6.5..=9.5).contains(&x) && (1.0..=15.0).contains(&y))
    };
    let clip = ClipRect {
        left: 7.3,
        top: 7.6,
        right: 8.9,
        bottom: 9.2,
    };
    let canvas = stroked_within(&cross, &pen, area, clip);
    let off = most_off(&canvas, &sampled_within(area, clip, plus));
    assert!(off <= 4.0, "cross: {off}");
}

#[test]
fn a_dash_pattern_too_fine_to_cut_is_clipped_as_its_average() {
    // Dashes of a twentieth of a pixel, drawn at their duty: within the
    // clip and nothing outside it.
    let dashes = [0.05, 0.05];
    let fine = Stroke {
        dashes: &dashes,
        ..pen(4.0, Join::Miter, Cap::Butt)
    };
    let clip = ClipRect {
        left: 3.5,
        top: 0.0,
        right: 9.25,
        bottom: 16.0,
    };
    let canvas = stroked_within(
        &line((0.0, 8.0), (16.0, 8.0)),
        &fine,
        region(0, 0, 16, 16),
        clip,
    );
    for y in 0..16 {
        for x in 0..16 {
            let a = canvas.alpha[(y * 16 + x) as usize];
            if !(3..10).contains(&x) {
                assert_eq!(a, 0, "{x},{y}");
            }
        }
    }
    assert!(canvas.alpha[8 * 16 + 5] > 0);
}

#[test]
fn a_stroke_within_a_clip_holding_its_region_is_as_with_none() {
    // In coverage and in work, to the unit: a triangle, and a bevelled
    // path past the region whose clipped fold read one cell a level off.
    let cases = [
        (
            vec![
                Segment::Move((2.0, 3.0)),
                Segment::Line((13.0, 4.0)),
                Segment::Line((6.0, 12.0)),
                Segment::Close,
            ],
            pen(2.5, Join::Round, Cap::Round),
        ),
        (
            vec![
                Segment::Move((1.6140747, 17.64556)),
                Segment::Line((10.905606, -3.3433814)),
                Segment::Line((14.006257, 2.7916284)),
                Segment::Line((-5.5474744, 16.423092)),
            ],
            pen(3.980865637415013, Join::Bevel, Cap::Butt),
        ),
    ];
    let area = region(0, 0, 16, 16);
    let holding = ClipRect {
        left: -0.5,
        top: -3.0,
        right: 16.25,
        bottom: 40.0,
    };
    for (path, pen) in &cases {
        let run = |clip: Option<ClipRect>| {
            let mut canvas = Canvas::new(area);
            let mut work = Work::new(DEFAULT_FILL_WORK);
            Rasterizer::new()
                .stroke_within(
                    &UNLIMITED,
                    path.iter().copied(),
                    &Affine::IDENTITY,
                    pen,
                    area,
                    clip,
                    &mut work,
                    &mut canvas,
                )
                .unwrap();
            (canvas.alpha, DEFAULT_FILL_WORK - work.left())
        };
        assert_eq!(run(Some(holding)), run(None));
    }
}

#[test]
fn a_clipped_stroke_after_a_fill_whose_side_fell_on_a_whole_cell_is_as_from_new() {
    // The painter shares one rasterizer: a fill clipped at a whole column
    // leaves its rises untaken, and a stroke clipped after it must not
    // read them.
    let area = region(0, 0, 16, 8);
    let clip = |right| ClipRect {
        left: 0.0,
        top: 0.0,
        right,
        bottom: 8.0,
    };
    let square = [
        Segment::Move((1.0, 1.0)),
        Segment::Line((1.0, 7.0)),
        Segment::Line((15.0, 7.0)),
        Segment::Line((15.0, 1.0)),
        Segment::Close,
    ];
    let path = line((2.0, 4.0), (14.0, 4.0));
    let pen = pen(3.0, Join::Miter, Cap::Butt);
    let stroke = |rasterizer: &mut Rasterizer| {
        let mut canvas = Canvas::new(area);
        let mut work = Work::new(DEFAULT_FILL_WORK);
        rasterizer
            .stroke_within(
                &UNLIMITED,
                path.iter().copied(),
                &Affine::IDENTITY,
                &pen,
                area,
                Some(clip(7.3)),
                &mut work,
                &mut canvas,
            )
            .unwrap();
        canvas.alpha
    };
    let mut shared = Rasterizer::new();
    let mut filled = Canvas::new(area);
    let mut work = Work::new(DEFAULT_FILL_WORK);
    shared
        .fill_within(
            &UNLIMITED,
            square.iter().copied(),
            &Affine::IDENTITY,
            Rule::NonZero,
            area,
            Some(clip(10.0)),
            &mut work,
            &mut filled,
        )
        .unwrap();
    assert_eq!(stroke(&mut shared), stroke(&mut Rasterizer::new()));
}

#[test]
fn a_clipped_stroke_is_charged_its_fine_rows_and_its_cut_rows() {
    // Cut on the left only: what the same stroke costs unclipped, 8
    // units a pixel row its cut cells' folds cost, and a cell more each
    // pixel row, as the cut edge's fine cells reach the pixel after.
    let path = line((-5.0, 8.0), (40.0, 8.0));
    let pen = pen(20.0, Join::Miter, Cap::Butt);
    let area = region(0, 0, 32, 16);
    let run = |clip: Option<ClipRect>| {
        let mut work = Work::new(DEFAULT_FILL_WORK);
        Rasterizer::new()
            .stroke_within(
                &UNLIMITED,
                path.iter().copied(),
                &Affine::IDENTITY,
                &pen,
                area,
                clip,
                &mut work,
                &mut Nothing,
            )
            .unwrap();
        DEFAULT_FILL_WORK - work.left()
    };
    let clip = ClipRect {
        left: 0.5,
        top: 0.0,
        right: 40.0,
        bottom: 16.0,
    };
    let (plain, clipped) = (run(None), run(Some(clip)));
    assert_eq!(clipped, plain + (8 + 1) * 16);
}

#[test]
fn rows_a_clips_top_cuts_are_their_share_past_their_cells() {
    // Two butt lines overlapping, 3 wide, from x = 2 past the region,
    // under a clip whose top cuts a fine row: past the lines' start each
    // pixel row is a run of its part within the clip.
    let path = [
        Segment::Move((2.0, 5.5)),
        Segment::Line((40.0, 5.5)),
        Segment::Move((2.0, 6.5)),
        Segment::Line((40.0, 6.5)),
    ];
    let area = region(0, 0, 16, 12);
    let clip = ClipRect {
        left: 0.0,
        top: 5.3,
        right: 16.0,
        bottom: 12.0,
    };
    let canvas = stroked_within(&path, &pen(3.0, Join::Miter, Cap::Butt), area, clip);
    let band = |x: f64, y: f64| (2.0..=40.0).contains(&x) && (4.0..=8.0).contains(&y);
    let off = most_off(&canvas, &sampled_within(area, clip, band));
    assert!(off <= 2.0, "{off}");
    assert_eq!(canvas.get(8, 5), 178);
}

/// Reports counted.
struct Reports(usize);

impl Spans for Reports {
    fn span(&mut self, _: i32, _: i32, _: &[u8]) {
        self.0 += 1;
    }
    fn solid(&mut self, _: i32, _: i32, _: u32, _: u8) {
        self.0 += 1;
    }
}

#[test]
fn a_narrow_clips_stroked_row_is_one_report() {
    let clip = ClipRect {
        left: 10.5,
        top: 0.0,
        right: 15.75,
        bottom: 8.0,
    };
    let mut reports = Reports(0);
    let mut work = Work::new(DEFAULT_FILL_WORK);
    Rasterizer::new()
        .stroke_within(
            &UNLIMITED,
            line((-5.0, 4.0), (40.0, 4.0)),
            &Affine::IDENTITY,
            &pen(20.0, Join::Miter, Cap::Butt),
            region(0, 0, 24, 8),
            Some(clip),
            &mut work,
            &mut reports,
        )
        .unwrap();
    assert_eq!(reports.0, 8);
    let canvas = stroked_within(
        &line((-5.0, 4.0), (40.0, 4.0)),
        &pen(20.0, Join::Miter, Cap::Butt),
        region(0, 0, 24, 8),
        clip,
    );
    let row: Vec<u8> = (9..17).map(|x| canvas.get(x, 3)).collect();
    assert_eq!(row, [0, 128, 255, 255, 255, 255, 191, 0]);
}

static UNLIMITED: td_alloc::Alloc = td_alloc::Alloc::UNLIMITED;
