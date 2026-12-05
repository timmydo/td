#![forbid(unsafe_code)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

//! Pixel and area oracles for the coverage rasterizer over hand-built
//! outlines: exact fills, half-pixel edges, winding, clamping, curve area
//! against the closed form, start-point independence and every refusal.

use td_ui::coverage::{
    Affine, ClipRect, FillError, Mask, Rasterizer, Region, Rule, Segment, Spans, Work, BAND_ROWS,
    DEFAULT_FILL_WORK, MAX_BAND_WIDTH, MAX_MASK_AXIS, MAX_OVERSAMPLED_AXIS,
};
use td_ui::sfnt::{Error, Outline, Point};

fn on(x: f32, y: f32) -> Point {
    Point { x, y, on: true }
}

fn off(x: f32, y: f32) -> Point {
    Point { x, y, on: false }
}

fn outline(contours: &[&[Point]]) -> Outline {
    let mut outline = Outline::new();
    for contour in contours {
        outline.push_contour(contour).unwrap();
    }
    outline
}

fn cover(outline: &Outline, scale: f32) -> Mask {
    let mut mask = Mask::default();
    Rasterizer::new()
        .rasterize(&UNLIMITED, outline, scale, &mut mask)
        .unwrap();
    assert_eq!(mask.alpha.len(), mask.width * mask.height);
    mask
}

fn rectangle(left: f32, bottom: f32, right: f32, top: f32) -> [Point; 4] {
    // Clockwise with y up: TrueType's outer direction.
    [
        on(left, bottom),
        on(left, top),
        on(right, top),
        on(right, bottom),
    ]
}

fn area(mask: &Mask) -> f64 {
    mask.alpha.iter().map(|&a| f64::from(a) / 255.0).sum()
}

#[test]
fn an_aligned_square_is_exactly_covered_and_placed() {
    let mask = cover(&outline(&[&rectangle(100.0, -200.0, 900.0, 600.0)]), 0.01);
    assert_eq!((mask.width, mask.height, mask.left, mask.top), (8, 8, 1, 6));
    assert!(mask.alpha.iter().all(|&a| a == 255), "{:?}", mask.alpha);
}

#[test]
fn half_pixel_edges_are_half_covered() {
    let mask = cover(&outline(&[&rectangle(50.0, 0.0, 850.0, 400.0)]), 0.01);
    assert_eq!((mask.width, mask.height, mask.left, mask.top), (9, 4, 0, 4));
    for y in 0..4 {
        let row: Vec<u8> = (0..9).map(|x| mask.get(x, y)).collect();
        assert_eq!(row, [128, 255, 255, 255, 255, 255, 255, 255, 128]);
    }
    let mask = cover(&outline(&[&rectangle(0.0, 25.0, 300.0, 275.0)]), 0.01);
    assert_eq!((mask.width, mask.height, mask.top), (3, 3, 3));
    let column: Vec<u8> = (0..3).map(|y| mask.get(1, y)).collect();
    assert_eq!(column, [191, 255, 191]);
}

#[test]
fn direction_does_not_matter_and_holes_and_overlaps_follow_the_winding() {
    let square = rectangle(0.0, 0.0, 1000.0, 1000.0);
    let mut reversed = square;
    reversed.reverse();
    assert_eq!(
        cover(&outline(&[&square]), 0.01),
        cover(&outline(&[&reversed]), 0.01)
    );

    let mut hole = rectangle(300.0, 300.0, 700.0, 700.0);
    hole.reverse();
    let mask = cover(&outline(&[&square, &hole]), 0.01);
    for y in 0..10 {
        for x in 0..10 {
            let inside = (3..7).contains(&x) && (3..7).contains(&y);
            assert_eq!(mask.get(x, y), if inside { 0 } else { 255 }, "({x}, {y})");
        }
    }

    // A second contour in the same direction adds winding; coverage clamps.
    let inner = rectangle(300.0, 300.0, 700.0, 700.0);
    let mask = cover(&outline(&[&square, &inner]), 0.01);
    assert!(mask.alpha.iter().all(|&a| a == 255));
}

#[test]
fn a_triangle_covers_its_area() {
    let triangle = [on(0.0, 0.0), on(1300.0, 3700.0), on(4100.0, 900.0)];
    let mask = cover(&outline(&[&triangle]), 0.01);
    assert_eq!(
        (mask.width, mask.height, mask.left, mask.top),
        (41, 37, 0, 37)
    );
    let expected = 0.5 * f64::abs(13.0 * 9.0 - 37.0 * 41.0);
    assert!(
        (area(&mask) - expected).abs() < 0.1,
        "{} vs {expected}",
        area(&mask)
    );
    assert!(
        mask.alpha.iter().any(|&a| a != 0 && a != 255),
        "antialiased edges"
    );
    // Every pixel against a 64x64 point-sampled reference, the vertex
    // pixels (where two edges share a pixel) included.
    let corners = [(0.0, 37.0), (13.0, 0.0), (41.0, 28.0)];
    let side = |(ax, ay): (f64, f64), (bx, by): (f64, f64), x: f64, y: f64| {
        (bx - ax) * (y - ay) - (by - ay) * (x - ax)
    };
    for y in 0..mask.height {
        for x in 0..mask.width {
            let mut inside = 0;
            for sy in 0..64 {
                for sx in 0..64 {
                    let (px, py) = (
                        x as f64 + (f64::from(sx) + 0.5) / 64.0,
                        y as f64 + (f64::from(sy) + 0.5) / 64.0,
                    );
                    let signs = [
                        side(corners[0], corners[1], px, py),
                        side(corners[1], corners[2], px, py),
                        side(corners[2], corners[0], px, py),
                    ];
                    if signs.iter().all(|&s| s >= 0.0) || signs.iter().all(|&s| s <= 0.0) {
                        inside += 1;
                    }
                }
            }
            let reference = f64::from(inside) / 4096.0;
            let got = f64::from(mask.get(x, y)) / 255.0;
            assert!(
                (got - reference).abs() < 3.0 / 255.0,
                "({x}, {y}): {got} vs {reference}"
            );
        }
    }
}

#[test]
fn a_curve_covers_the_parabolic_segment() {
    // Chord along the bottom and one control point: the enclosed area is
    // two thirds of the control triangle's, whatever the flattening does.
    let segment = [on(0.0, 0.0), off(10000.0, 20000.0), on(20000.0, 0.0)];
    let mask = cover(&outline(&[&segment]), 0.01);
    let expected = 2.0 / 3.0 * 0.5 * 200.0 * 200.0;
    let relative = (area(&mask) - expected).abs() / expected;
    assert!(relative < 0.002, "{} vs {expected}", area(&mask));
    assert_eq!((mask.width, mask.height, mask.top), (200, 200, 200));
}

#[test]
fn an_all_off_curve_contour_implies_its_on_curve_midpoints() {
    // Four off-curve corners make a closed curve through the edge
    // midpoints; its area is the square's less four parabolic caps.
    let square = [
        off(0.0, 0.0),
        off(0.0, 10000.0),
        off(10000.0, 10000.0),
        off(10000.0, 0.0),
    ];
    let mask = cover(&outline(&[&square]), 0.01);
    let diamond = 0.5 * 100.0 * 100.0;
    let caps = 4.0 * (2.0 / 3.0) * (0.5 * 100.0 * 25.0);
    let expected = diamond + caps;
    assert!(
        (area(&mask) - expected).abs() / expected < 0.002,
        "{}",
        area(&mask)
    );
}

#[test]
fn the_contour_start_point_does_not_matter() {
    let contour = [
        on(0.0, 0.0),
        off(0.0, 800.0),
        on(400.0, 900.0),
        off(900.0, 900.0),
        off(900.0, 300.0),
        on(500.0, 0.0),
    ];
    let reference = cover(&outline(&[&contour]), 0.037);
    for shift in 1..contour.len() {
        let mut rotated = contour;
        rotated.rotate_left(shift);
        let mask = cover(&outline(&[&rotated]), 0.037);
        assert_eq!(
            (mask.width, mask.height, mask.left, mask.top),
            (
                reference.width,
                reference.height,
                reference.left,
                reference.top
            )
        );
        for (a, b) in mask.alpha.iter().zip(&reference.alpha) {
            assert!(a.abs_diff(*b) <= 1, "rotation {shift}");
        }
    }
}

#[test]
fn empty_and_degenerate_outlines_are_empty_masks() {
    let mut mask = Mask {
        width: 3,
        height: 1,
        left: 5,
        top: 5,
        alpha: vec![1, 2, 3],
    };
    Rasterizer::new()
        .rasterize(&UNLIMITED, &Outline::new(), 1.0, &mut mask)
        .unwrap();
    assert_eq!(mask, Mask::default());
    let line = outline(&[&[on(0.0, 0.0), on(0.0, 500.0)]]);
    assert_eq!(cover(&line, 0.01), Mask::default());
    let dot = outline(&[&[on(5.0, 5.0)]]);
    assert_eq!(cover(&dot, 1.0), Mask::default());
}

#[test]
fn refusals_leave_the_mask_untouched() {
    let square = outline(&[&rectangle(0.0, 0.0, 1000.0, 1000.0)]);
    let before = cover(&square, 0.01);
    let mut rasterizer = Rasterizer::new();
    for scale in [0.0, -1.0, f32::NAN, f32::INFINITY] {
        let mut mask = before.clone();
        assert_eq!(
            rasterizer.rasterize(&UNLIMITED, &square, scale, &mut mask),
            Err(Error::Malformed("coverage scale"))
        );
        assert_eq!(mask, before);
    }
    let axis = MAX_MASK_AXIS as f32;
    let mut mask = before.clone();
    assert_eq!(
        rasterizer.rasterize(&UNLIMITED, &square, (axis + 1.0) / 1000.0, &mut mask),
        Err(Error::Limit("coverage"))
    );
    assert_eq!(mask, before);
    let exact = cover(&square, axis / 1000.0);
    assert_eq!((exact.width, exact.height), (MAX_MASK_AXIS, MAX_MASK_AXIS));
    let far = outline(&[&rectangle(1e30, 0.0, 1e30 + 1.0, 1.0)]);
    assert_eq!(
        rasterizer.rasterize(&UNLIMITED, &far, 1.0, &mut mask),
        Err(Error::Limit("coverage"))
    );
    let overflow = outline(&[&rectangle(0.0, 0.0, f32::MAX, 1.0)]);
    assert_eq!(
        rasterizer.rasterize(&UNLIMITED, &overflow, 2.0, &mut mask),
        Err(Error::Limit("coverage"))
    );
    assert_eq!(mask, before);
}

#[test]
fn the_rasterizer_is_reusable_across_sizes() {
    let big = outline(&[&rectangle(0.0, 0.0, 1000.0, 1000.0)]);
    let small = outline(&[&rectangle(0.0, 0.0, 250.0, 250.0)]);
    let mut rasterizer = Rasterizer::new();
    let mut mask = Mask::default();
    rasterizer
        .rasterize(&UNLIMITED, &big, 0.1, &mut mask)
        .unwrap();
    rasterizer
        .rasterize(&UNLIMITED, &small, 0.01, &mut mask)
        .unwrap();
    assert_eq!(mask, cover(&small, 0.01));
}

#[test]
fn flagged_overlaps_resolve_on_the_finer_grid() {
    // Two identical half-pixel rectangles: summed, the edge reads full;
    // flagged, each grid pixel clamps first and the union reads half.
    let half = rectangle(25.0, 0.0, 75.0, 100.0);
    let mut both = outline(&[&half, &half]);
    assert_eq!(cover(&both, 0.01).alpha, [255]);
    both.set_overlap();
    assert_eq!(cover(&both, 0.01).alpha, [128]);
    // Partly overlapping: the union covers nine tenths.
    let a = rectangle(0.0, 0.0, 60.0, 100.0);
    let b = rectangle(40.0, 0.0, 90.0, 100.0);
    let mut partly = outline(&[&a, &b]);
    partly.set_overlap();
    assert_eq!(cover(&partly, 0.01).alpha, [230]);
    // A flagged outline without overlap covers as it would unflagged:
    // without curves, areas add exactly, so only rounding differs.
    let triangle = [on(0.0, 0.0), on(1300.0, 3700.0), on(4100.0, 900.0)];
    let plain = cover(&outline(&[&triangle]), 0.01);
    let mut flagged = outline(&[&triangle]);
    flagged.set_overlap();
    let fine = cover(&flagged, 0.01);
    assert_eq!(
        (fine.width, fine.height, fine.left, fine.top),
        (plain.width, plain.height, plain.left, plain.top)
    );
    for (a, b) in fine.alpha.iter().zip(&plain.alpha) {
        assert!(a.abs_diff(*b) <= 1, "{a} {b}");
    }
    assert!((area(&fine) - area(&plain)).abs() < 0.2);
    // Past the finer grid's axis the outline is covered unrefined.
    let axis = MAX_OVERSAMPLED_AXIS as f32 + 1.0;
    let wide = rectangle(0.0, 0.0, axis * 100.0, 100.0);
    let mut large = outline(&[&half, &half, &wide]);
    let summed = cover(&large, 0.01);
    large.set_overlap();
    assert_eq!(cover(&large, 0.01), summed);
}

#[test]
fn a_mask_reads_zero_outside_itself() {
    let mask = Mask {
        width: 3,
        height: 2,
        left: 0,
        top: 0,
        alpha: vec![1, 2, 3, 4, 5, 6],
    };
    assert_eq!((mask.get(2, 1), mask.get(0, 1)), (6, 4));
    assert_eq!(mask.get(3, 0), 0);
    assert_eq!(mask.get(0, 2), 0);
    assert_eq!(mask.get(1, usize::MAX / 3), 0);
    assert_eq!(mask.get(usize::MAX, usize::MAX), 0);
}

/// A fill's reports gathered into the region's cells, each checked to be
/// inside the region, after the report before it and over no cell twice.
struct Canvas {
    region: Region,
    alpha: Vec<u8>,
    reported: Vec<bool>,
    after: (i32, i32),
    spans: usize,
    solids: usize,
}

impl Canvas {
    fn new(region: Region) -> Self {
        let cells = ((region.right - region.left) * (region.bottom - region.top)) as usize;
        Self {
            region,
            alpha: vec![0; cells],
            reported: vec![false; cells],
            after: (i32::MIN, i32::MIN),
            spans: 0,
            solids: 0,
        }
    }

    fn width(&self) -> i32 {
        self.region.right - self.region.left
    }

    fn get(&self, x: i32, y: i32) -> u8 {
        let (x, y) = (x - self.region.left, y - self.region.top);
        self.alpha[(y * self.width() + x) as usize]
    }

    fn put(&mut self, y: i32, x: i32, alpha: impl ExactSizeIterator<Item = u8>) {
        let len = alpha.len() as i32;
        let r = self.region;
        assert!(y >= r.top && y < r.bottom && x >= r.left && x + len <= r.right);
        assert!(
            (y, x) >= self.after,
            "report at {x},{y} before {:?}",
            self.after
        );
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
        self.spans += 1;
        self.put(y, x, alpha.iter().copied());
    }

    fn solid(&mut self, y: i32, x: i32, len: u32, alpha: u8) {
        self.solids += 1;
        self.put(y, x, std::iter::repeat_n(alpha, len as usize));
    }
}

fn region(left: i32, top: i32, right: i32, bottom: i32) -> Region {
    Region {
        left,
        top,
        right,
        bottom,
    }
}

fn shift(e: f64, f: f64, scale: f64) -> Affine {
    Affine {
        a: scale,
        d: scale,
        e,
        f,
        ..Affine::IDENTITY
    }
}

fn fill_by(path: &[Segment], map: Affine, rule: Rule, area: Region) -> (Canvas, u64) {
    let mut canvas = Canvas::new(area);
    let mut work = Work::new(DEFAULT_FILL_WORK);
    Rasterizer::new()
        .fill(
            &UNLIMITED,
            path.iter().copied(),
            &map,
            rule,
            area,
            &mut work,
            &mut canvas,
        )
        .unwrap();
    (canvas, DEFAULT_FILL_WORK - work.left())
}

fn fill(path: &[Segment], area: Region) -> Canvas {
    fill_by(path, Affine::IDENTITY, Rule::NonZero, area).0
}

fn rect(left: f32, top: f32, right: f32, bottom: f32) -> Vec<Segment> {
    vec![
        Segment::Move((left, top)),
        Segment::Line((right, top)),
        Segment::Line((right, bottom)),
        Segment::Line((left, bottom)),
        Segment::Close,
    ]
}

/// Four cubics, each a quarter, clockwise (y down) or the other way.
fn circle(cx: f32, cy: f32, r: f32, clockwise: bool) -> Vec<Segment> {
    let k = 0.552_284_8 * r;
    let quarters = [
        (
            (cx + r, cy),
            (cx + r, cy + k),
            (cx + k, cy + r),
            (cx, cy + r),
        ),
        (
            (cx, cy + r),
            (cx - k, cy + r),
            (cx - r, cy + k),
            (cx - r, cy),
        ),
        (
            (cx - r, cy),
            (cx - r, cy - k),
            (cx - k, cy - r),
            (cx, cy - r),
        ),
        (
            (cx, cy - r),
            (cx + k, cy - r),
            (cx + r, cy - k),
            (cx + r, cy),
        ),
    ];
    let mut path = vec![Segment::Move((cx + r, cy))];
    if clockwise {
        path.extend(quarters.map(|(_, a, b, end)| Segment::Cubic(a, b, end)));
    } else {
        path.extend(
            quarters
                .iter()
                .rev()
                .map(|&(start, a, b, _)| Segment::Cubic(b, a, start)),
        );
    }
    path.push(Segment::Close);
    path
}

/// The exact area a path of lines and cubics encloses, by Green's
/// theorem over each cubic cut into many lines in f64.
fn enclosed(path: &[Segment]) -> f64 {
    let (mut pen, mut start, mut twice) = ((0.0f64, 0.0f64), (0.0, 0.0), 0.0);
    let mut edge = |from: (f64, f64), to: (f64, f64)| twice += from.0 * to.1 - to.0 * from.1;
    let f = |p: (f32, f32)| (f64::from(p.0), f64::from(p.1));
    for segment in path {
        match *segment {
            Segment::Move(to) => {
                edge(pen, start);
                (pen, start) = (f(to), f(to));
            }
            Segment::Line(to) => {
                edge(pen, f(to));
                pen = f(to);
            }
            Segment::Cubic(a, b, c) => {
                let (p0, p1, p2, p3) = (pen, f(a), f(b), f(c));
                let mut last = p0;
                for step in 1..=20_000 {
                    let t = f64::from(step) / 20_000.0;
                    let u = 1.0 - t;
                    let at = |i: usize| {
                        let v = |p: (f64, f64)| if i == 0 { p.0 } else { p.1 };
                        u * u * u * v(p0)
                            + 3.0 * u * u * t * v(p1)
                            + 3.0 * u * t * t * v(p2)
                            + t * t * t * v(p3)
                    };
                    let next = (at(0), at(1));
                    edge(last, next);
                    last = next;
                }
                pen = p3;
            }
            Segment::Quad(..) => panic!("no quadratics here"),
            Segment::Close => {
                edge(pen, start);
                pen = start;
            }
        }
    }
    edge(pen, start);
    (twice / 2.0).abs()
}

/// The part of the cell from `low` to `low + 1` that `from..to` covers.
fn overlap(low: f64, from: f64, to: f64) -> f64 {
    (to.min(low + 1.0) - from.max(low)).max(0.0)
}

#[test]
fn a_rectangle_at_fractional_offsets_covers_each_pixel_by_its_overlap() {
    for (area, (left, top, right, bottom)) in [
        (region(0, 0, 12, 12), (1.3, 2.6, 7.85, 9.1)),
        (region(-7, -3, 9, 20), (-5.45, -0.2, 3.03, 17.95)),
        (region(0, 0, 40, 40), (0.5, 0.25, 39.75, 39.5)),
    ] {
        let canvas = fill(&rect(left, top, right, bottom), area);
        for y in area.top..area.bottom {
            for x in area.left..area.right {
                let (x0, y0) = (f64::from(x), f64::from(y));
                let expected = overlap(x0, f64::from(left), f64::from(right))
                    * overlap(y0, f64::from(top), f64::from(bottom));
                let got = f64::from(canvas.get(x, y));
                assert!(
                    (got - expected * 255.0).abs() <= 1.0,
                    "{x},{y}: {got} for {expected}"
                );
            }
        }
    }
}

#[test]
fn a_circle_covers_its_area_within_the_flattening_tolerance() {
    for (cx, cy, r) in [(50.2, 50.7, 40.3), (20.0, 20.0, 3.1), (64.5, 63.25, 63.0)] {
        let path = circle(cx, cy, r, true);
        let canvas = fill(&path, region(0, 0, 130, 130));
        let exact = enclosed(&path);
        // Each chord strays at most 1/32 px, losing at most 2/3 of that
        // along it: a 48th of the perimeter.
        let tolerance = std::f64::consts::TAU * f64::from(r) / 48.0 + 0.5;
        let got = canvas.area();
        assert!(
            (got - exact).abs() <= tolerance,
            "r {r}: {got} for {exact} within {tolerance}"
        );
    }
}

#[test]
fn a_ring_is_a_hole_by_even_odd_and_a_disc_by_nonzero() {
    let mut same = circle(40.0, 40.0, 30.0, true);
    same.extend(circle(40.0, 40.0, 15.0, true));
    let mut opposite = circle(40.0, 40.0, 30.0, true);
    opposite.extend(circle(40.0, 40.0, 15.0, false));
    let outer = enclosed(&circle(40.0, 40.0, 30.0, true));
    let inner = enclosed(&circle(40.0, 40.0, 15.0, true));
    let area = region(0, 0, 80, 80);
    let cases = [
        (&same, Rule::NonZero, outer, 255),
        (&same, Rule::EvenOdd, outer - inner, 0),
        (&opposite, Rule::NonZero, outer - inner, 0),
        (&opposite, Rule::EvenOdd, outer - inner, 0),
    ];
    for (path, rule, expected, centre) in cases {
        let (canvas, _) = fill_by(path, Affine::IDENTITY, rule, area);
        // Within a 48th of both perimeters, as for one circle.
        let error = canvas.area() - expected;
        assert!(error.abs() < 6.0, "{rule:?}: {error}");
        assert_eq!(canvas.get(40, 40), centre, "{rule:?}");
        assert_eq!(canvas.get(40, 18), 255, "{rule:?}");
    }
}

#[test]
fn twice_the_scale_box_filtered_is_the_same_coverage() {
    // Shapes apart, so each cell's area is its four quarters' sum; their
    // slanted edges cross every band seam at fractional columns. A curve
    // is flattened to a 32nd of a pixel at either scale, so its cells may
    // differ by that much.
    let mut path = vec![
        Segment::Move((3.3, 2.1)),
        Segment::Line((30.7, 5.9)),
        Segment::Line((8.2, 29.4)),
        Segment::Close,
    ];
    path.extend(rect(40.2, 35.6, 61.9, 37.3));
    let curved = circle(44.6, 43.3, 16.2, true);
    let slanted = [
        Segment::Move((5.0, 1.3)),
        Segment::Line((9.0, 1.3)),
        Segment::Line((58.7, 62.2)),
        Segment::Line((54.7, 62.2)),
        Segment::Close,
    ];
    let cases = [
        (&path[..], (0.0, 0.0), 2.0),
        (&slanted[..], (0.37, 0.71), 2.0),
        (&curved[..], (0.21, 0.6), 2.0 + 255.0 / 32.0),
    ];
    for (path, offset, within) in cases {
        let one_map = shift(offset.0, offset.1, 1.0);
        let (one, _) = fill_by(path, one_map, Rule::NonZero, region(0, 0, 64, 64));
        let two_map = shift(2.0 * offset.0, 2.0 * offset.1, 2.0);
        let (two, _) = fill_by(path, two_map, Rule::NonZero, region(0, 0, 128, 128));
        for y in 0..64 {
            for x in 0..64 {
                let sum: u32 = [(0, 0), (1, 0), (0, 1), (1, 1)]
                    .iter()
                    .map(|&(dx, dy)| u32::from(two.get(2 * x + dx, 2 * y + dy)))
                    .sum();
                let filtered = f64::from(sum) / 4.0;
                let got = f64::from(one.get(x, y));
                assert!(
                    (filtered - got).abs() <= within,
                    "{x},{y}: {got} for {filtered}"
                );
            }
        }
    }
}

#[test]
fn a_shape_past_the_right_edge_is_a_solid_run_after_its_last_edge() {
    let area = region(0, 0, 16, 8);
    let canvas = fill(&rect(2.5, 1.0, 1000.0, 5.0), area);
    for y in 0..8 {
        let row: Vec<u8> = (0..16).map(|x| canvas.get(x, y)).collect();
        let mut expected = [0u8; 16];
        if (1..5).contains(&y) {
            expected[2] = 128;
            expected[3..].fill(255);
        }
        assert_eq!(row, expected, "row {y}");
    }
    assert_eq!((canvas.spans, canvas.solids), (4, 4));
}

/// The area of polygon `points` within the box from `lo` to `hi`: the
/// polygon cut to each side in turn (Sutherland and Hodgman), then its
/// shoelace.
fn area_within(points: &[(f64, f64)], lo: (f64, f64), hi: (f64, f64)) -> f64 {
    if lo.0 >= hi.0 || lo.1 >= hi.1 {
        return 0.0;
    }
    let mut polygon = points.to_vec();
    for (axis, side, low) in [
        (0, lo.0, true),
        (0, hi.0, false),
        (1, lo.1, true),
        (1, hi.1, false),
    ] {
        let at = |p: (f64, f64)| if axis == 0 { p.0 } else { p.1 };
        let inside = |p: (f64, f64)| if low { at(p) >= side } else { at(p) <= side };
        let mut cut = vec![];
        for (i, &p) in polygon.iter().enumerate() {
            let q = polygon[(i + 1) % polygon.len()];
            if inside(p) {
                cut.push(p);
            }
            if inside(p) != inside(q) {
                let t = (side - at(p)) / (at(q) - at(p));
                cut.push((p.0 + (q.0 - p.0) * t, p.1 + (q.1 - p.1) * t));
            }
        }
        polygon = cut;
        if polygon.is_empty() {
            return 0.0;
        }
    }
    let twice: f64 = (0..polygon.len())
        .map(|i| {
            let (p, q) = (polygon[i], polygon[(i + 1) % polygon.len()]);
            p.0 * q.1 - q.0 * p.1
        })
        .sum();
    (twice / 2.0).abs()
}

fn fill_within(path: &[Segment], area: Region, clip: ClipRect) -> Canvas {
    fill_within_by(path, Rule::NonZero, area, clip).0
}

/// The fill within `clip` by `rule`, and what td-ui charged it.
fn fill_within_by(path: &[Segment], rule: Rule, area: Region, clip: ClipRect) -> (Canvas, u64) {
    let mut canvas = Canvas::new(area);
    let mut work = Work::new(DEFAULT_FILL_WORK);
    Rasterizer::new()
        .fill_within(
            &UNLIMITED,
            path.iter().copied(),
            &Affine::IDENTITY,
            rule,
            area,
            Some(clip),
            &mut work,
            &mut canvas,
        )
        .unwrap();
    (canvas, DEFAULT_FILL_WORK - work.left())
}

/// Every cell of `canvas` within a level of `expected`'s share of it.
fn assert_cells(canvas: &Canvas, expected: impl Fn(f64, f64) -> f64) {
    let r = canvas.region;
    for y in r.top..r.bottom {
        for x in r.left..r.right {
            let want = expected(f64::from(x), f64::from(y)) * 255.0;
            let got = f64::from(canvas.get(x, y));
            assert!((got - want).abs() <= 1.0, "{x},{y}: {got} for {want}");
        }
    }
}

const CLIP: ClipRect = ClipRect {
    left: 3.25,
    top: 2.5,
    right: 13.7,
    bottom: 9.4,
};

#[test]
fn a_fill_within_a_clip_is_its_area_within_it_exactly() {
    // The clip's own rectangle, its edges in the same places; one inside
    // it within a pixel of each side, and past it at the top and bottom
    // within a pixel; one past every side; and a slanted arrow, not
    // convex, across every side.
    let polygons: &[&[(f32, f32)]] = &[
        &[(3.25, 2.5), (13.7, 2.5), (13.7, 9.4), (3.25, 9.4)],
        &[(3.6, 2.2), (13.4, 2.2), (13.4, 9.9), (3.6, 9.9)],
        &[(-5.0, -5.0), (100.0, -5.0), (100.0, 100.0), (-5.0, 100.0)],
        &[
            (1.2, 5.1),
            (17.6, 0.4),
            (11.3, 6.0),
            (18.9, 12.8),
            (2.4, 13.1),
        ],
    ];
    let area = region(0, 0, 20, 14);
    for polygon in polygons {
        let mut path = vec![Segment::Move(polygon[0])];
        path.extend(polygon[1..].iter().map(|&p| Segment::Line(p)));
        path.push(Segment::Close);
        let points: Vec<(f64, f64)> = polygon
            .iter()
            .map(|&(x, y)| (f64::from(x), f64::from(y)))
            .collect();
        let canvas = fill_within(&path, area, CLIP);
        assert_cells(&canvas, |x, y| {
            let lo = (x.max(CLIP.left), y.max(CLIP.top));
            let hi = ((x + 1.0).min(CLIP.right), (y + 1.0).min(CLIP.bottom));
            area_within(&points, lo, hi)
        });
    }
}

#[test]
fn a_curve_wholly_right_of_a_clip_winds_as_its_chord_there() {
    // A D whose bow, from x = 12 out, is all right of the clip: within it
    // the D is its rectangle, by either rule, and so when its left side
    // is in the side's cell.
    for left in [2.0f32, 9.2] {
        let path = [
            Segment::Move((left, 2.0)),
            Segment::Line((12.0, 2.0)),
            Segment::Cubic((20.0, 2.0), (20.0, 10.0), (12.0, 10.0)),
            Segment::Line((left, 10.0)),
            Segment::Close,
        ];
        let clip = ClipRect {
            left: 0.0,
            top: 0.0,
            right: 9.5,
            bottom: 12.0,
        };
        let square = [
            (f64::from(left), 2.0),
            (12.0, 2.0),
            (12.0, 10.0),
            (f64::from(left), 10.0),
        ];
        for rule in [Rule::NonZero, Rule::EvenOdd] {
            let (canvas, _) = fill_within_by(&path, rule, region(0, 0, 24, 12), clip);
            assert_cells(&canvas, |x, y| {
                area_within(&square, (x, y), ((x + 1.0).min(9.5), y + 1.0))
            });
        }
    }
}

#[test]
fn a_run_past_a_clip_ends_at_its_right_side() {
    // A shape past the region's right edge is a solid run to it; within
    // a clip, to the clip's side, its last cell a third covered.
    let area = region(0, 0, 16, 8);
    let clip = ClipRect {
        left: -4.0,
        top: 0.0,
        right: 9.3,
        bottom: 8.0,
    };
    let canvas = fill_within(&rect(2.5, 1.0, 1000.0, 5.0), area, clip);
    for y in 0..8 {
        let row: Vec<u8> = (0..16).map(|x| canvas.get(x, y)).collect();
        let mut expected = [0u8; 16];
        if (1..5).contains(&y) {
            expected[2] = 128;
            expected[3..9].fill(255);
            expected[9] = 77;
        }
        assert_eq!(row, expected, "row {y}");
    }
}

#[test]
fn a_clip_of_no_area_fills_nothing_and_one_not_finite_is_refused() {
    let area = region(0, 0, 8, 8);
    let square = rect(1.0, 1.0, 7.0, 7.0);
    let clip = |left, top, right, bottom| ClipRect {
        left,
        top,
        right,
        bottom,
    };
    // No width, no height, either turned about, and wholly right of the
    // region.
    for clip in [
        clip(3.0, 2.0, 3.0, 6.0),
        clip(1.0, 4.5, 7.0, 4.5),
        clip(5.0, 1.0, 2.0, 7.0),
        clip(1.0, 6.0, 7.0, 2.5),
        clip(9.0, 0.0, 12.0, 8.0),
    ] {
        let canvas = fill_within(&square, area, clip);
        assert_eq!(canvas.spans + canvas.solids, 0, "{clip:?}");
    }
    for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        for side in 0..4 {
            let mut sides = [0.0, 0.0, 8.0, 8.0];
            sides[side] = bad;
            let [left, top, right, bottom] = sides;
            let mut work = Work::new(DEFAULT_FILL_WORK);
            let refused = Rasterizer::new().fill_within(
                &UNLIMITED,
                square.iter().copied(),
                &Affine::IDENTITY,
                Rule::NonZero,
                area,
                Some(clip(left, top, right, bottom)),
                &mut work,
                &mut Nothing,
            );
            assert_eq!(refused, Err(FillError::Size), "{sides:?}");
        }
    }
}

/// A rectangle's left, top, right and bottom.
type Sides = (f32, f32, f32, f32);

/// Rectangles, each with its winding (1 drawn clockwise, -1 the other
/// way), as a path of their subpaths.
fn wound(rects: &[(Sides, i32)]) -> Vec<Segment> {
    let mut path = vec![];
    for &((left, top, right, bottom), winding) in rects {
        for _ in 0..winding.unsigned_abs() {
            let mut sides = rect(left, top, right, bottom);
            if winding < 0 {
                sides = vec![
                    Segment::Move((left, top)),
                    Segment::Line((left, bottom)),
                    Segment::Line((right, bottom)),
                    Segment::Line((right, top)),
                    Segment::Close,
                ];
            }
            path.extend(sides);
        }
    }
    path
}

/// The coverage of the cell at `x`, `y` within `clip` of rectangles each
/// winding as `wound` makes them, by `rule`, as a cell is read: the
/// fold of the mean winding over its part within the clip, times that
/// part's area. Where the part winds alike throughout, that is the
/// truth. The cell is cut at every side into parts, each winding as its
/// centre does.
fn wound_within(rects: &[(Sides, i32)], rule: Rule, clip: ClipRect, (x, y): (f64, f64)) -> f64 {
    let (left, top) = (x.max(clip.left), y.max(clip.top));
    let (right, bottom) = ((x + 1.0).min(clip.right), (y + 1.0).min(clip.bottom));
    if left >= right || top >= bottom {
        return 0.0;
    }
    let cuts = |low: f64, high: f64, sides: &dyn Fn(&Sides) -> [f32; 2]| {
        let mut at = vec![low, high];
        for (r, _) in rects {
            for side in sides(r) {
                let side = f64::from(side);
                if side > low && side < high {
                    at.push(side);
                }
            }
        }
        at.sort_by(f64::total_cmp);
        at
    };
    let xs = cuts(left, right, &|r| [r.0, r.2]);
    let ys = cuts(top, bottom, &|r| [r.1, r.3]);
    let mut wound = 0.0;
    for row in ys.windows(2) {
        for column in xs.windows(2) {
            let (cx, cy) = ((column[0] + column[1]) / 2.0, (row[0] + row[1]) / 2.0);
            let winding: i32 = rects
                .iter()
                .filter(|((l, t, r, b), _)| {
                    cx > f64::from(*l)
                        && cx < f64::from(*r)
                        && cy > f64::from(*t)
                        && cy < f64::from(*b)
                })
                .map(|(_, w)| w)
                .sum();
            wound += f64::from(winding) * (column[1] - column[0]) * (row[1] - row[0]);
        }
    }
    let part = (right - left) * (bottom - top);
    let mean = (wound / part).abs();
    let folded = match rule {
        Rule::NonZero => mean.min(1.0),
        Rule::EvenOdd => 1.0 - (mean % 2.0 - 1.0).abs(),
    };
    folded * part
}

#[test]
fn a_winding_past_one_within_a_clip_is_folded_on_its_part_inside() {
    // Overlaps winding 2 and 3, a frame whose inner square winds 2 (a
    // hole by even-odd), and windings against each other, through clips
    // whose sides cut cells at fractions, the frame's case at the
    // painter's own: each cell the fold of each part's winding, not of
    // its sum.
    let shapes: &[&[(Sides, i32)]] = &[
        &[((1.0, 1.0, 10.0, 7.0), 1), ((5.0, 1.0, 15.0, 7.0), 1)],
        &[((1.0, 1.0, 15.0, 7.0), 1), ((4.0, 2.0, 12.0, 6.0), 1)],
        &[((2.0, 0.5, 14.0, 7.5), 3)],
        &[((1.0, 1.0, 12.0, 7.0), 2), ((4.25, 2.0, 15.0, 6.5), -1)],
        &[((0.6, 1.2, 9.3, 6.6), -2), ((3.0, 0.0, 13.6, 8.0), -1)],
    ];
    let clips = [
        ClipRect {
            left: 0.0,
            top: 3.5,
            right: 16.0,
            bottom: 8.0,
        },
        ClipRect {
            left: 2.3,
            top: 1.6,
            right: 12.7,
            bottom: 6.2,
        },
        ClipRect {
            left: 4.6,
            top: 0.25,
            right: 14.4,
            bottom: 3.75,
        },
    ];
    let area = region(0, 0, 16, 8);
    for rects in shapes {
        let path = wound(rects);
        for clip in clips {
            for rule in [Rule::NonZero, Rule::EvenOdd] {
                let (canvas, _) = fill_within_by(&path, rule, area, clip);
                for y in 0..8 {
                    for x in 0..16 {
                        let want = wound_within(rects, rule, clip, (f64::from(x), f64::from(y)));
                        let got = f64::from(canvas.get(x, y)) / 255.0;
                        assert!(
                            (got - want).abs() * 255.0 <= 1.0,
                            "{rects:?} {clip:?} {rule:?} at {x},{y}: {got} for {want}"
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn a_clip_past_the_region_at_a_fraction_cuts_nothing_of_it() {
    // The region from (2, 1); the clip's left, top and right half a cell
    // past it, a shape's slanted side crossing the region's top and its
    // right side between the region's and the clip's: as the region's own
    // sides, in coverage and in work.
    let area = region(2, 1, 14, 9);
    let shape = vec![
        Segment::Move((0.7, 0.2)),
        Segment::Line((14.25, 0.2)),
        Segment::Line((14.25, 8.6)),
        Segment::Line((5.0, 8.6)),
        Segment::Close,
    ];
    let clip = ClipRect {
        left: 0.5,
        top: 0.5,
        right: 14.5,
        bottom: 20.0,
    };
    let (canvas, within) = fill_within_by(&shape, Rule::NonZero, area, clip);
    let (plain, work) = fill_by(&shape, Affine::IDENTITY, Rule::NonZero, area);
    assert_eq!(canvas.alpha, plain.alpha);
    assert_eq!(within, work);
}

#[test]
fn a_slanted_edge_is_cut_at_the_clips_bottom_where_it_crosses_it() {
    // A triangle whose slanted side crosses the clip's bottom (and top)
    // within the region: the part above it, exactly.
    let points = [(2.0f32, 0.5f32), (14.0, 11.5), (2.0, 11.5)];
    let path = vec![
        Segment::Move(points[0]),
        Segment::Line(points[1]),
        Segment::Line(points[2]),
        Segment::Close,
    ];
    let clip = ClipRect {
        left: 0.0,
        top: 2.3,
        right: 16.0,
        bottom: 6.6,
    };
    let canvas = fill_within(&path, region(0, 0, 16, 12), clip);
    let polygon: Vec<(f64, f64)> = points
        .iter()
        .map(|&(x, y)| (f64::from(x), f64::from(y)))
        .collect();
    assert_cells(&canvas, |x, y| {
        let lo = (x.max(clip.left), y.max(clip.top));
        let hi = ((x + 1.0).min(clip.right), (y + 1.0).min(clip.bottom));
        area_within(&polygon, lo, hi)
    });
}

#[test]
fn a_clips_right_side_costs_what_the_region_does() {
    // Past a fractional right side a row is a run to the side's cell and
    // that cell, not a span of every cell: about the work of the same
    // fill unclipped.
    let area = region(0, 0, 1024, 64);
    let shape = rect(-5.0, -5.0, 1030.0, 70.0);
    let clip = ClipRect {
        left: 0.5,
        top: 0.5,
        right: 1023.5,
        bottom: 63.5,
    };
    let (canvas, within) = fill_within_by(&shape, Rule::NonZero, area, clip);
    let (_, plain) = fill_by(&shape, Affine::IDENTITY, Rule::NonZero, area);
    assert!(within <= plain + 8 * 64, "{within} against {plain}");
    assert_eq!(canvas.get(1023, 10), 128);
    assert_eq!(canvas.get(500, 10), 255);
    assert!(canvas.solids >= 62, "{}", canvas.solids);
}

#[test]
fn lines_right_of_a_clip_are_not_edges() {
    // 35,000 teeth right of a clip, past an edge bound of 65,536: kept
    // beside the rows they rise in, they make no edges.
    let mut path = vec![Segment::Move((5.0, 0.0)), Segment::Line((500.0, 0.0))];
    for i in 0..35_000 {
        let y = 1024.0 * (i as f32 + 0.5) / 35_000.0;
        path.push(Segment::Line((600.0, y)));
        path.push(Segment::Line((500.0, y + 0.01)));
    }
    path.push(Segment::Line((500.0, 1024.0)));
    path.push(Segment::Line((5.0, 1024.0)));
    path.push(Segment::Close);
    let area = region(0, 0, 1024, 1024);
    let clip = ClipRect {
        left: 10.5,
        top: 0.0,
        right: 12.75,
        bottom: 1024.0,
    };
    let mut canvas = Canvas::new(area);
    let mut work = Work::new(DEFAULT_FILL_WORK);
    let mut rasterizer = Rasterizer::new().with_edge_limit(1 << 16);
    let filled = rasterizer.fill_within(
        &UNLIMITED,
        path.iter().copied(),
        &Affine::IDENTITY,
        Rule::NonZero,
        area,
        Some(clip),
        &mut work,
        &mut canvas,
    );
    assert_eq!(filled, Ok(()));
    for y in [0, 500, 1023] {
        let row: Vec<u8> = (9..14).map(|x| canvas.get(x, y)).collect();
        assert_eq!(row, [0, 128, 255, 191, 0], "row {y}");
    }
    // Each line is still charged, at least 2.
    assert!(DEFAULT_FILL_WORK - work.left() >= 70_000 * 2);
    // The rises are the cover's alone: one after it with a side again,
    // after one whose side fell on a whole cell, is as from new.
    let square = rect(1.0, 1.0, 15.0, 7.0);
    let clip = |right| ClipRect {
        left: 0.0,
        top: 0.0,
        right,
        bottom: 8.0,
    };
    let area = region(0, 0, 16, 8);
    let mut first = Canvas::new(area);
    let mut work = Work::new(DEFAULT_FILL_WORK);
    let rule = Rule::NonZero;
    let map = Affine::IDENTITY;
    let whole = rasterizer.fill_within(
        &UNLIMITED,
        square.iter().copied(),
        &map,
        rule,
        area,
        Some(clip(10.0)),
        &mut work,
        &mut first,
    );
    assert_eq!(whole, Ok(()));
    let mut again = Canvas::new(area);
    let cut = rasterizer.fill_within(
        &UNLIMITED,
        square.iter().copied(),
        &map,
        rule,
        area,
        Some(clip(10.5)),
        &mut work,
        &mut again,
    );
    assert_eq!(cut, Ok(()));
    assert_eq!(again.alpha, fill_within(&square, area, clip(10.5)).alpha);
    assert_eq!(again.get(10, 3), 128);
}

#[test]
fn a_sliver_of_a_cell_within_a_clip_is_its_share() {
    // A clip a hundredth of a cell into column 10: 2.55 levels, rounded
    // to 3, not taken as none.
    let clip = ClipRect {
        left: 0.0,
        top: 0.0,
        right: 10.01,
        bottom: 8.0,
    };
    let canvas = fill_within(&rect(1.0, 1.0, 15.0, 7.0), region(0, 0, 16, 8), clip);
    assert_eq!(canvas.get(10, 3), 3);
    assert_eq!(canvas.get(11, 3), 0);
}

/// The part of the cell at `x`, `y` where v < u - 0.3, integrated across
/// the cell.
fn below_diagonal(x: f64, y: f64) -> f64 {
    let steps = 20_000;
    (0..steps)
        .map(|i| {
            let u = x + (f64::from(i) + 0.5) / f64::from(steps);
            (u - 0.3 - y).clamp(0.0, 1.0)
        })
        .sum::<f64>()
        / f64::from(steps)
}

#[test]
fn coordinates_far_past_the_region_cost_no_accuracy() {
    // Vertices at ±2²⁹ (exact in f32), the map's 0.3 only in f64: the
    // diagonal edge crosses the region, the others are far outside it.
    let far = (1u32 << 29) as f32;
    let path = [
        Segment::Move((-far, -far)),
        Segment::Line((far, -far)),
        Segment::Line((far, far)),
        Segment::Close,
    ];
    for area in [region(0, 0, 24, 24), region(-40, -40, -16, -16)] {
        let (canvas, _) = fill_by(&path, shift(0.3, 0.0, 1.0), Rule::NonZero, area);
        for y in area.top..area.bottom {
            for x in area.left..area.right {
                let expected = 255.0 * below_diagonal(f64::from(x), f64::from(y));
                let got = f64::from(canvas.get(x, y));
                assert!(
                    (got - expected).abs() <= 1.0,
                    "{x},{y}: {got} for {expected}"
                );
            }
        }
    }
}

#[test]
fn a_curve_far_larger_than_the_region_is_cut_to_its_size() {
    // A circle of radius 5·10⁸ whose top, at row 20, crosses the region:
    // its centre placed by the map, in f64.
    let path = circle(0.0, 0.0, 5e8, true);
    let map = shift(32.5, 5e8 + 20.0, 1.0);
    let (canvas, spent) = fill_by(&path, map, Rule::NonZero, region(0, 0, 64, 64));
    for y in 0..64 {
        for x in [0, 31, 63] {
            assert_eq!(canvas.get(x, y), if y < 20 { 0 } else { 255 }, "{x},{y}");
        }
    }
    assert!(spent < 20_000, "{spent}");
}

#[test]
fn a_tall_fill_keeps_one_band_of_scratch() {
    let area = region(0, 0, 100, 4096);
    let mut rasterizer = Rasterizer::new();
    let mut canvas = Canvas::new(area);
    let mut work = Work::new(DEFAULT_FILL_WORK);
    let path = circle(50.0, 2048.0, 2000.0, true);
    rasterizer
        .fill(
            &UNLIMITED,
            path,
            &Affine::IDENTITY,
            Rule::NonZero,
            area,
            &mut work,
            &mut canvas,
        )
        .unwrap();
    assert_eq!(rasterizer.band_cells(), 102 * BAND_ROWS);
    assert_eq!(canvas.get(50, 2048), 255);
    assert_eq!(canvas.get(50, 47), 0);
    assert_eq!(canvas.get(50, 49), 255);
}

#[test]
fn the_default_work_is_the_budget_its_time_bound_is_measured_for() {
    // td-ui/DESIGN.md's "Cost" times hostile ops spending 2²⁸ units at
    // most 1.4 s, and the corpus's costliest stroke at 8192 pixels fits
    // it 1.8 times over: a change to it is a change to those.
    assert_eq!(DEFAULT_FILL_WORK, 1 << 28);
}

#[test]
fn a_fill_spends_its_work_exactly_and_is_refused_past_it() {
    // Five segments; the two vertical lines cross three rows each, two
    // more units apiece; three rows resolved from column 1 to the right
    // edge's remainder at 6, seven units apiece. The left edge is half a
    // cell in, so a sum left over from a refused fill would show.
    let path = rect(1.5, 1.0, 5.0, 4.0);
    let area = region(0, 0, 8, 8);
    let (canvas, spent) = fill_by(&path, Affine::IDENTITY, Rule::NonZero, area);
    assert_eq!(spent, 5 + 2 * 5 + 3 * 7);
    for y in 0..8 {
        let row: Vec<u8> = (0..8).map(|x| canvas.get(x, y)).collect();
        let covered = [0, 128, 255, 255, 255, 0, 0, 0];
        assert_eq!(row, if (1..4).contains(&y) { covered } else { [0; 8] });
    }
    let mut rasterizer = Rasterizer::new();
    for (units, refused) in [(spent, false), (spent - 1, true)] {
        let mut work = Work::new(units);
        let filled = rasterizer.fill(
            &UNLIMITED,
            path.iter().copied(),
            &Affine::IDENTITY,
            Rule::NonZero,
            area,
            &mut work,
            &mut Canvas::new(area),
        );
        assert_eq!(filled.err(), refused.then_some(FillError::Work));
    }
    // Refused part way, the rasterizer is left clean for the next fill.
    let mut again = Canvas::new(area);
    let mut work = Work::new(spent);
    rasterizer
        .fill(
            &UNLIMITED,
            path,
            &Affine::IDENTITY,
            Rule::NonZero,
            area,
            &mut work,
            &mut again,
        )
        .unwrap();
    assert_eq!(again.alpha, canvas.alpha);
}

#[test]
fn a_region_past_the_band_width_or_a_map_out_of_range_is_refused() {
    // Stated apart for the crates that mount coverage without `picture`.
    assert_eq!(MAX_BAND_WIDTH, td_ui::picture::MAX_PICTURE_AXIS);
    let axis = MAX_BAND_WIDTH as i32;
    let mut rasterizer = Rasterizer::new();
    let path = rect(0.0, 0.0, 1.0, 1.0);
    let mut cases = vec![];
    for (area, map, expected) in [
        (region(0, 0, axis, 1), Affine::IDENTITY, Ok(())),
        (
            region(-1, 0, axis, 1),
            Affine::IDENTITY,
            Err(FillError::Size),
        ),
        (region(0, 0, 1, axis), Affine::IDENTITY, Ok(())),
        (
            region(0, 0, 1, axis + 1),
            Affine::IDENTITY,
            Err(FillError::Size),
        ),
        (
            region(0, 0, 4, 4),
            shift(f64::NAN, 0.0, 1.0),
            Err(FillError::Size),
        ),
        (
            region(0, 0, 4, 4),
            shift(0.0, 0.0, f64::INFINITY),
            Err(FillError::Size),
        ),
        (region(5, 5, 5, 9), Affine::IDENTITY, Ok(())),
    ] {
        let mut work = Work::new(DEFAULT_FILL_WORK);
        let filled = rasterizer.fill(
            &UNLIMITED,
            path.iter().copied(),
            &map,
            Rule::NonZero,
            area,
            &mut work,
            &mut Nothing,
        );
        cases.push((filled, expected));
    }
    for (filled, expected) in cases {
        assert_eq!(filled, expected);
    }
}

/// A sink for fills whose reports are not looked at.
struct Nothing;

impl Spans for Nothing {
    fn span(&mut self, _: i32, _: i32, _: &[u8]) {}
    fn solid(&mut self, _: i32, _: i32, _: u32, _: u8) {}
}

/// The area of a simple polygon inside the unit cell at `x`, `y`: the
/// polygon clipped to each of the cell's four sides in turn, then the
/// shoelace formula, whichever way it winds.
fn cell_area(polygon: &[(f64, f64)], x: f64, y: f64) -> f64 {
    let mut points = polygon.to_vec();
    for (vertical, bound, above) in [
        (true, x, true),
        (true, x + 1.0, false),
        (false, y, true),
        (false, y + 1.0, false),
    ] {
        let value = |p: (f64, f64)| if vertical { p.0 } else { p.1 };
        let inside = |p: (f64, f64)| {
            if above {
                value(p) >= bound
            } else {
                value(p) <= bound
            }
        };
        let mut kept = vec![];
        for i in 0..points.len() {
            let (p, q) = (points[i], points[(i + 1) % points.len()]);
            if inside(p) {
                kept.push(p);
            }
            if inside(p) != inside(q) {
                let t = (bound - value(p)) / (value(q) - value(p));
                kept.push((p.0 + (q.0 - p.0) * t, p.1 + (q.1 - p.1) * t));
            }
        }
        points = kept;
        if points.is_empty() {
            return 0.0;
        }
    }
    let twice: f64 = (0..points.len())
        .map(|i| {
            let (p, q) = (points[i], points[(i + 1) % points.len()]);
            p.0 * q.1 - q.0 * p.1
        })
        .sum();
    (twice / 2.0).abs()
}

/// A closed path through `polygon`'s points.
fn path_of(polygon: &[(f64, f64)]) -> Vec<Segment> {
    let point = |&(x, y): &(f64, f64)| (x as f32, y as f32);
    let mut path = vec![Segment::Move(point(&polygon[0]))];
    path.extend(polygon[1..].iter().map(|p| Segment::Line(point(p))));
    path.push(Segment::Close);
    path
}

/// Every cell of `canvas` within `within` of the disjoint simple polygons'
/// exact coverage.
fn assert_covers(canvas: &Canvas, polygons: &[&[(f64, f64)]], within: f64) {
    let r = canvas.region;
    for y in r.top..r.bottom {
        for x in r.left..r.right {
            let area: f64 = polygons
                .iter()
                .map(|polygon| cell_area(polygon, f64::from(x), f64::from(y)))
                .sum();
            let got = f64::from(canvas.get(x, y));
            assert!(
                (got - 255.0 * area).abs() <= within,
                "{x},{y}: {got} for {}",
                255.0 * area
            );
        }
    }
}

/// A cubic's outline sampled densely, its start excluded.
fn sampled(p: [(f64, f64); 4]) -> Vec<(f64, f64)> {
    let [p0, p1, p2, p3] = p;
    (1..=4000)
        .map(|i| {
            let t = f64::from(i) / 4000.0;
            let u = 1.0 - t;
            let (a, b, c, d) = (u * u * u, 3.0 * u * u * t, 3.0 * u * t * t, t * t * t);
            (
                a * p0.0 + b * p1.0 + c * p2.0 + d * p3.0,
                a * p0.1 + b * p1.1 + c * p2.1 + d * p3.1,
            )
        })
        .collect()
}

#[test]
fn edges_crossing_the_left_and_right_edges_are_split_where_they_cross() {
    // A slanted edge across the left edge, and edges right to left across
    // both, each shape wound both ways.
    let area = region(0, 0, 16, 16);
    let shapes: [&[(f64, f64)]; 2] = [
        &[(-8.3, 2.2), (12.6, 2.2), (12.6, 14.7)],
        &[(20.5, 1.3), (-6.2, 9.8), (-6.2, 13.1), (20.5, 4.6)],
    ];
    for shape in shapes {
        for reversed in [false, true] {
            let mut polygon = shape.to_vec();
            if reversed {
                polygon.reverse();
            }
            assert_covers(&fill(&path_of(&polygon), area), &[&polygon], 1.0);
        }
    }
}

#[test]
fn a_solid_run_is_the_winding_past_the_last_edge_under_either_rule() {
    // Two rectangles past the right edge, with fractional tops and
    // bottoms: their windings sum to 0.75, 1, 1.75 and 2 along the runs.
    let area = region(0, 0, 16, 8);
    let mut path = rect(2.5, 1.25, 1000.0, 4.75);
    path.extend(rect(6.0, 2.0, 1000.0, 6.5));
    for rule in [Rule::NonZero, Rule::EvenOdd] {
        let (canvas, _) = fill_by(&path, Affine::IDENTITY, rule, area);
        for y in 0..8 {
            for x in 0..16 {
                let (x0, y0) = (f64::from(x), f64::from(y));
                let sum = overlap(x0, 2.5, 1000.0) * overlap(y0, 1.25, 4.75)
                    + overlap(x0, 6.0, 1000.0) * overlap(y0, 2.0, 6.5);
                let covered = match rule {
                    Rule::NonZero => sum.min(1.0),
                    Rule::EvenOdd => {
                        let wound = sum % 2.0;
                        if wound > 1.0 {
                            2.0 - wound
                        } else {
                            wound
                        }
                    }
                };
                let got = f64::from(canvas.get(x, y));
                assert!(
                    (got - 255.0 * covered).abs() <= 1.0,
                    "{rule:?} {x},{y}: {got} for {covered}"
                );
            }
        }
        assert!(canvas.solids >= 4, "{rule:?}: {}", canvas.solids);
    }
}

#[test]
fn open_subpaths_are_closed_at_each_move_and_at_the_end() {
    let first = [(1.5, 1.2), (10.7, 3.1), (4.2, 13.6)];
    let second = [(13.1, 2.4), (22.6, 2.4), (17.9, 14.2)];
    let point = |&(x, y): &(f64, f64)| (x as f32, y as f32);
    let mut open = vec![];
    let mut closed = vec![];
    for triangle in [&first, &second] {
        open.push(Segment::Move(point(&triangle[0])));
        open.extend(triangle[1..].iter().map(|p| Segment::Line(point(p))));
        closed.extend(path_of(triangle));
    }
    let area = region(0, 0, 24, 16);
    let canvas = fill(&open, area);
    assert_covers(&canvas, &[&first, &second], 1.0);
    assert_eq!(canvas.alpha, fill(&closed, area).alpha);
}

#[test]
fn a_curve_reaching_less_than_a_cell_into_each_edge_of_the_region_is_drawn() {
    // A tab from outside each edge, its end a cubic bowed between half a
    // cell and nine tenths of one inside the region: its control points
    // stay within one cell of that edge.
    let (w, h) = (16.0, 16.0);
    let tabs: [[(f64, f64); 6]; 4] = [
        [
            (4.0, -5.0),
            (4.0, 0.5),
            (4.0, 0.9),
            (12.0, 0.9),
            (12.0, 0.5),
            (12.0, -5.0),
        ],
        [
            (4.0, h + 5.0),
            (4.0, h - 0.5),
            (4.0, h - 0.9),
            (12.0, h - 0.9),
            (12.0, h - 0.5),
            (12.0, h + 5.0),
        ],
        [
            (w + 5.0, 4.0),
            (w - 0.5, 4.0),
            (w - 0.9, 4.0),
            (w - 0.9, 12.0),
            (w - 0.5, 12.0),
            (w + 5.0, 12.0),
        ],
        [
            (-5.0, 4.0),
            (0.5, 4.0),
            (0.9, 4.0),
            (0.9, 12.0),
            (0.5, 12.0),
            (-5.0, 12.0),
        ],
    ];
    let point = |&(x, y): &(f64, f64)| (x as f32, y as f32);
    for [a, b, c1, c2, d, e] in tabs {
        let path = [
            Segment::Move(point(&a)),
            Segment::Line(point(&b)),
            Segment::Cubic(point(&c1), point(&c2), point(&d)),
            Segment::Line(point(&e)),
            Segment::Close,
        ];
        let mut polygon = vec![a, b];
        polygon.extend(sampled([b, c1, c2, d]));
        polygon.push(e);
        let canvas = fill(&path, region(0, 0, 16, 16));
        assert_covers(&canvas, &[&polygon], 2.0);
    }
}

#[test]
fn a_quadratic_is_filled_as_the_cubic_it_is() {
    let (from, control, to) = ((2.0, 20.0), (16.0, -12.0), (30.0, 20.0));
    let path = [
        Segment::Move(from),
        Segment::Quad(control, to),
        Segment::Close,
    ];
    let f = |p: (f32, f32)| (f64::from(p.0), f64::from(p.1));
    let (p0, c, p3) = (f(from), f(control), f(to));
    let lift = |end: (f64, f64)| {
        (
            end.0 + 2.0 / 3.0 * (c.0 - end.0),
            end.1 + 2.0 / 3.0 * (c.1 - end.1),
        )
    };
    let mut polygon = vec![p0];
    polygon.extend(sampled([p0, lift(p0), lift(p3), p3]));
    assert_covers(&fill(&path, region(0, 0, 32, 24)), &[&polygon], 9.0);
}

#[test]
fn a_rotated_and_skewed_map_places_every_point() {
    let map = Affine {
        a: 0.8,
        b: 0.6,
        c: -0.3,
        d: 0.9,
        e: 12.3,
        f: 1.7,
    };
    let corners = [(2.0, 3.0), (10.0, 3.0), (10.0, 7.0), (2.0, 7.0)];
    for reversed in [false, true] {
        let mut corners = corners.to_vec();
        if reversed {
            corners.reverse();
        }
        let mapped: Vec<(f64, f64)> = corners
            .iter()
            .map(|&(x, y)| (map.a * x + map.c * y + map.e, map.b * x + map.d * y + map.f))
            .collect();
        let (canvas, _) = fill_by(&path_of(&corners), map, Rule::NonZero, region(0, 0, 24, 24));
        assert_covers(&canvas, &[&mapped], 1.0);
    }
}

#[test]
fn a_cubic_and_a_slanted_line_spend_their_work_exactly() {
    // Four segments. The cubic is a straight one, its control points a
    // third and two thirds along it, so one piece, one line: 1 + 1 + 9
    // rows and columns + 2. The closing line crosses three rows, 5. Rows
    // 1 to 3 resolve from column 1 to 3, 5 and 7: 3 + 5 + 7 cells and a
    // unit each.
    let cubic = [
        Segment::Move((1.0, 1.0)),
        Segment::Cubic((3.0, 2.0), (5.0, 3.0), (7.0, 4.0)),
        Segment::Line((1.0, 4.0)),
        Segment::Close,
    ];
    let (_, spent) = fill_by(&cubic, Affine::IDENTITY, Rule::NonZero, region(0, 0, 8, 8));
    assert_eq!(spent, 4 + (1 + 1 + 11) + 5 + (4 + 6 + 8));
    // The slanted line crosses two rows and eight columns, 12; the
    // closing line two rows, 4; rows 1 and 2 resolve to columns 5 and 9.
    let slanted = [
        Segment::Move((1.0, 1.0)),
        Segment::Line((9.0, 3.0)),
        Segment::Line((1.0, 3.0)),
        Segment::Close,
    ];
    let (_, spent) = fill_by(
        &slanted,
        Affine::IDENTITY,
        Rule::NonZero,
        region(0, 0, 12, 8),
    );
    assert_eq!(spent, 4 + 12 + 4 + (6 + 10));
}

/// A glyph with a hole and curves, at a scale that makes it 30 by 26.
fn curved_glyph() -> (Outline, f32) {
    let ring = [
        on(100.0, 0.0),
        off(100.0, 700.0),
        on(500.0, 700.0),
        off(900.0, 700.0),
        on(900.0, 0.0),
    ];
    let hole = [
        on(400.0, 200.0),
        on(600.0, 200.0),
        on(600.0, 400.0),
        on(400.0, 400.0),
    ];
    (outline(&[&ring, &hole]), 0.0365)
}

#[test]
fn refused_scratch_refuses_the_cover_untouched_and_a_retry_covers_alike() {
    use td_alloc::with_reservation_limit;
    let (glyph, scale) = curved_glyph();
    let expected = cover(&glyph, scale);
    let garbage = Mask {
        width: 2,
        height: 1,
        left: 5,
        top: 6,
        alpha: vec![9, 9],
    };
    let mut refused = 0;
    for limit in 0..16 {
        let mut rasterizer = Rasterizer::new();
        let mut mask = garbage.clone();
        match with_reservation_limit(0, || {
            rasterizer.rasterize(&td_alloc::Alloc::new(limit), &glyph, scale, &mut mask)
        }) {
            Ok(()) => {
                assert_eq!(mask, expected);
                break;
            }
            Err(error) => {
                assert_eq!(error, Error::Limit("coverage"));
                assert_eq!(mask, garbage, "limit {limit}");
                refused += 1;
                rasterizer
                    .rasterize(&UNLIMITED, &glyph, scale, &mut mask)
                    .unwrap();
                assert_eq!(mask, expected);
            }
        }
    }
    // The mask, the column totals, the cells and the touched rows.
    assert_eq!(refused, 4);
    let path = circle(20.3, 30.7, 17.9, true);
    let area = region(0, 0, 40, 64);
    let reference = fill(&path, area);
    let mut refused = 0;
    for limit in 0..64 {
        let mut rasterizer = Rasterizer::new();
        let mut canvas = Canvas::new(area);
        let mut work = Work::new(DEFAULT_FILL_WORK);
        let filled = with_reservation_limit(0, || {
            rasterizer.fill(
                &td_alloc::Alloc::new(limit),
                path.iter().copied(),
                &Affine::IDENTITY,
                Rule::NonZero,
                area,
                &mut work,
                &mut canvas,
            )
        });
        match filled {
            Ok(()) => {
                assert_eq!(canvas.alpha, reference.alpha);
                break;
            }
            Err(error) => {
                assert_eq!(error, FillError::Alloc, "limit {limit}");
                refused += 1;
                let mut again = Canvas::new(area);
                let mut work = Work::new(DEFAULT_FILL_WORK);
                rasterizer
                    .fill(
                        &UNLIMITED,
                        path.iter().copied(),
                        &Affine::IDENTITY,
                        Rule::NonZero,
                        area,
                        &mut work,
                        &mut again,
                    )
                    .unwrap();
                assert_eq!(again.alpha, reference.alpha);
            }
        }
    }
    // The row, the cells, the touched rows, the edges as they grow, the
    // band starts, the order and the active edges.
    assert!(refused >= 7, "{refused}");
}

#[test]
fn a_fill_leaves_the_scratch_clean_for_the_glyph_or_fill_after_it() {
    // Its right edge ends inside the last column, so its remainder lands
    // in a spare one; a slanted edge leaves tails across columns.
    let mut spill = rect(2.3, 1.2, 15.6, 9.7);
    spill.extend([
        Segment::Move((4.1, 10.2)),
        Segment::Line((15.8, 10.9)),
        Segment::Line((9.3, 11.8)),
        Segment::Close,
    ]);
    let spill_area = region(0, 0, 16, 12);
    let (glyph, scale) = curved_glyph();
    let glyph_alone = cover(&glyph, scale);
    let other = circle(11.4, 9.6, 8.3, true);
    let other_area = region(0, 0, 23, 20);
    let other_alone = fill(&other, other_area);
    let (_, spill_spent) = fill_by(&spill, Affine::IDENTITY, Rule::NonZero, spill_area);
    let mut rasterizer = Rasterizer::new();
    let fill_with = |rasterizer: &mut Rasterizer, path: &[Segment], area, units| {
        let mut canvas = Canvas::new(area);
        let mut work = Work::new(units);
        let filled = rasterizer.fill(
            &UNLIMITED,
            path.iter().copied(),
            &Affine::IDENTITY,
            Rule::NonZero,
            area,
            &mut work,
            &mut canvas,
        );
        (filled, canvas)
    };
    let glyph_after = |rasterizer: &mut Rasterizer| {
        let mut mask = Mask::default();
        rasterizer
            .rasterize(&UNLIMITED, &glyph, scale, &mut mask)
            .unwrap();
        mask
    };
    // A fill, then a glyph; a fill, then a fill at another width.
    assert!(fill_with(&mut rasterizer, &spill, spill_area, spill_spent)
        .0
        .is_ok());
    assert_eq!(glyph_after(&mut rasterizer), glyph_alone);
    assert!(fill_with(&mut rasterizer, &spill, spill_area, spill_spent)
        .0
        .is_ok());
    let (filled, canvas) = fill_with(&mut rasterizer, &other, other_area, DEFAULT_FILL_WORK);
    assert!(filled.is_ok());
    assert_eq!(canvas.alpha, other_alone.alpha);
    // A fill refused at its last row, then a glyph and a fill.
    for next_is_glyph in [true, false] {
        let refused = fill_with(&mut rasterizer, &spill, spill_area, spill_spent - 1).0;
        assert_eq!(refused, Err(FillError::Work));
        if next_is_glyph {
            assert_eq!(glyph_after(&mut rasterizer), glyph_alone);
        } else {
            let (filled, canvas) =
                fill_with(&mut rasterizer, &other, other_area, DEFAULT_FILL_WORK);
            assert!(filled.is_ok());
            assert_eq!(canvas.alpha, other_alone.alpha);
        }
    }
}

#[test]
fn a_point_past_f64s_range_refuses_the_fill() {
    let huge = Affine {
        a: 1e308,
        ..Affine::IDENTITY
    };
    let inf = f32::INFINITY;
    let cases: &[(&[Segment], Affine)] = &[
        (&rect(1.0, 1.0, 10.0, 3.0), huge),
        (
            &[
                Segment::Move((1.0, 1.0)),
                Segment::Line((inf, 2.0)),
                Segment::Line((1.0, 3.0)),
            ],
            Affine::IDENTITY,
        ),
        (
            &[
                Segment::Move((1.0, 1.0)),
                Segment::Cubic((2.0, 1.0), (f32::NAN, 2.0), (1.0, 3.0)),
            ],
            Affine::IDENTITY,
        ),
        (
            &[
                Segment::Move((1.0, 1.0)),
                Segment::Quad((inf, 1.0), (1.0, 3.0)),
            ],
            Affine::IDENTITY,
        ),
        (
            &[Segment::Move((1.0, 1.0)), Segment::Move((inf, 3.0))],
            Affine::IDENTITY,
        ),
        // Out to infinity and back along one row, then down and back: no
        // line through the infinite point crosses a row. (Under the
        // identity an infinite x makes y NaN, 0 times infinity; here x
        // alone is mapped past f64's range, and x = 1 onto 0.)
        (
            &[
                Segment::Move((1.0, 2.0)),
                Segment::Line((1e10, 2.0)),
                Segment::Line((1.0, 2.0)),
                Segment::Line((1.0, 4.0)),
            ],
            Affine {
                a: 1e300,
                e: -1e300,
                ..Affine::IDENTITY
            },
        ),
    ];
    for (path, map) in cases {
        let mut work = Work::new(DEFAULT_FILL_WORK);
        let filled = Rasterizer::new().fill(
            &UNLIMITED,
            path.iter().copied(),
            map,
            Rule::NonZero,
            region(0, 0, 16, 8),
            &mut work,
            &mut Nothing,
        );
        assert_eq!(filled, Err(FillError::Size), "{path:?}");
    }
}

#[test]
fn a_fill_past_its_edge_bound_is_refused_and_lets_its_room_go() {
    // Each cubic starts inside and loops far left, so nearly every line
    // it is flattened into is kept as an edge on the left side.
    let mut path = vec![];
    for i in 0..2_000 {
        let y = i as f32 * 0.39;
        path.push(Segment::Move((100.0, y)));
        path.push(Segment::Cubic(
            (-61_000.0, y),
            (-61_000.0, y + 8.0),
            (100.0, y + 8.0),
        ));
    }
    let area = region(0, 0, 8192, 8192);
    let mut rasterizer = Rasterizer::new();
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
    assert_eq!(filled, Err(FillError::Edges));
    // A band of the region's width, not the 32 MiB its edges took.
    let held = rasterizer.held_bytes();
    assert!(held < 1 << 20, "{held}");
    // Under the bound, the same rasterizer fills on.
    let canvas = {
        let mut canvas = Canvas::new(region(0, 0, 16, 16));
        let mut work = Work::new(DEFAULT_FILL_WORK);
        rasterizer
            .fill(
                &UNLIMITED,
                rect(2.0, 2.0, 6.0, 6.0),
                &Affine::IDENTITY,
                Rule::NonZero,
                region(0, 0, 16, 16),
                &mut work,
                &mut canvas,
            )
            .unwrap();
        canvas
    };
    assert_eq!(canvas.area(), 16.0);
}

#[test]
fn a_point_past_two_to_the_hundred_refuses_the_fill_and_one_at_it_fills() {
    let bound = 2f32.powi(100);
    let past = f32::from_bits(bound.to_bits() + 1);
    let fill_with = |path: &[Segment], map: &Affine| {
        let mut canvas = Canvas::new(region(0, 0, 16, 16));
        let mut work = Work::new(DEFAULT_FILL_WORK);
        let filled = Rasterizer::new().fill(
            &UNLIMITED,
            path.iter().copied(),
            map,
            Rule::NonZero,
            region(0, 0, 16, 16),
            &mut work,
            &mut canvas,
        );
        (filled, canvas)
    };
    // A diamond about the region's corner with its vertices on the bound:
    // its sides lie far outside the region, which it covers.
    let diamond = |r: f32| {
        vec![
            Segment::Move((-r, 0.0)),
            Segment::Line((0.0, -r)),
            Segment::Line((r, 0.0)),
            Segment::Line((0.0, r)),
        ]
    };
    let (filled, canvas) = fill_with(&diamond(bound), &Affine::IDENTITY);
    assert_eq!(filled, Ok(()));
    assert_eq!(canvas.area(), 256.0);
    let (filled, _) = fill_with(&diamond(past), &Affine::IDENTITY);
    assert_eq!(filled, Err(FillError::Size));
    // Past it on one side of one axis alone, each other point within it.
    for far in [(-past, 0.0), (0.0, past), (0.0, -past)] {
        let path = [
            Segment::Move((-bound, -bound)),
            Segment::Line((bound, -bound)),
            Segment::Line(far),
            Segment::Line((bound, bound)),
        ];
        let (filled, _) = fill_with(&path, &Affine::IDENTITY);
        assert_eq!(filled, Err(FillError::Size), "{far:?}");
    }
    // Past it along one row, so no line through it crosses a row.
    let spike = [
        Segment::Move((1.0, 2.0)),
        Segment::Line((past, 2.0)),
        Segment::Line((1.0, 2.0)),
        Segment::Line((3.0, 4.0)),
    ];
    let (filled, _) = fill_with(&spike, &Affine::IDENTITY);
    assert_eq!(filled, Err(FillError::Size));
    // A triangle through the region at ±10²⁰⁰, whose clip's products
    // would pass f64's range.
    let far = Affine {
        a: 1e199,
        d: 1e199,
        ..Affine::IDENTITY
    };
    let triangle = [
        Segment::Move((-10.0, -10.0)),
        Segment::Line((10.0, -10.0)),
        Segment::Line((-10.0, 10.0)),
    ];
    let (filled, _) = fill_with(&triangle, &far);
    assert_eq!(filled, Err(FillError::Size));
}

/// A closed path of exactly `count` edges in one cell, so each edge is
/// cheap: up and down one line, and for an odd count a turn through a
/// third point.
fn edges_in_one_cell(count: usize) -> impl Iterator<Item = Segment> {
    let (low, middle, high) = ((0.2, 0.2), (0.3, 0.5), (0.8, 0.8));
    let pairs = if count.is_multiple_of(2) {
        count
    } else {
        count - 3
    };
    let turn = if count.is_multiple_of(2) { 0 } else { 2 };
    std::iter::once(Segment::Move(low))
        .chain((0..pairs).map(move |i| Segment::Line(if i % 2 == 0 { high } else { low })))
        .chain([middle, high].into_iter().take(turn).map(Segment::Line))
}

fn fill_into(
    rasterizer: &mut Rasterizer,
    path: impl IntoIterator<Item = Segment>,
    area: Region,
) -> Result<(), FillError> {
    let mut work = Work::new(DEFAULT_FILL_WORK);
    rasterizer.fill(
        &UNLIMITED,
        path,
        &Affine::IDENTITY,
        Rule::NonZero,
        area,
        &mut work,
        &mut Nothing,
    )
}

#[test]
fn a_fill_of_exactly_its_edge_bound_fills_and_one_more_is_refused() {
    // `MAX_FILL_EDGES`, by value.
    const BOUND: usize = 1 << 20;
    let area = region(0, 0, 4, 4);
    let mut rasterizer = Rasterizer::new();
    assert_eq!(
        fill_into(&mut rasterizer, edges_in_one_cell(BOUND), area),
        Ok(())
    );
    assert_eq!(
        fill_into(&mut rasterizer, edges_in_one_cell(BOUND + 1), area),
        Err(FillError::Edges)
    );
    // The odd path is closed as counted: one edge fewer fills.
    assert_eq!(
        fill_into(&mut rasterizer, edges_in_one_cell(BOUND - 1), area),
        Ok(())
    );
}

#[test]
fn a_finished_fill_keeps_room_for_16384_edges_exactly_and_lets_more_go() {
    // An edge's room is 24 bytes and its two band indices 8.
    const KEPT: usize = 16384;
    let area = region(0, 0, 4, 64);
    let mut rasterizer = Rasterizer::new();
    // Past the room kept, from the first fill on: nothing of its edges
    // is held after it, as after a fill with none.
    assert_eq!(
        fill_into(&mut rasterizer, edges_in_one_cell(KEPT + 1), area),
        Ok(())
    );
    let bare = rasterizer.held_bytes();
    let mut empty = Rasterizer::new();
    assert_eq!(
        fill_into(&mut empty, [Segment::Move((1.0, 1.0))], area),
        Ok(())
    );
    assert_eq!(bare, empty.held_bytes());
    // Exactly the room kept: each of the three grows to it and stays.
    assert_eq!(
        fill_into(&mut rasterizer, edges_in_one_cell(KEPT), area),
        Ok(())
    );
    assert_eq!(rasterizer.held_bytes(), bare + KEPT * 32);
    assert_eq!(
        fill_into(&mut rasterizer, edges_in_one_cell(KEPT + 1), area),
        Ok(())
    );
    assert_eq!(rasterizer.held_bytes(), bare);
    // A finished fill whose 20,000 edges run down all four bands, carried
    // from band to band, lets its room go too.
    let mut path = vec![Segment::Move((0.5, 0.5))];
    for i in 0..20_000 {
        path.push(Segment::Line(if i % 2 == 0 {
            (3.5, 63.5)
        } else {
            (0.5, 0.5)
        }));
    }
    assert_eq!(fill_into(&mut rasterizer, path, area), Ok(()));
    assert_eq!(rasterizer.held_bytes(), bare);
}

#[test]
fn a_narrow_clips_row_is_one_report() {
    // Its cut first cell, a run of three and the cut side cell are one
    // span.
    let area = region(0, 0, 24, 8);
    let clip = ClipRect {
        left: 10.5,
        top: 0.0,
        right: 15.75,
        bottom: 8.0,
    };
    let canvas = fill_within(&rect(-5.0, -5.0, 40.0, 20.0), area, clip);
    assert_eq!((canvas.spans, canvas.solids), (8, 0));
    let row: Vec<u8> = (9..17).map(|x| canvas.get(x, 3)).collect();
    assert_eq!(row, [0, 128, 255, 255, 255, 255, 191, 0]);
}

static UNLIMITED: td_alloc::Alloc = td_alloc::Alloc::UNLIMITED;
