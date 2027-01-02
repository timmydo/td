#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

//! The vector painter against an independent reference painter and
//! against what is known outright: gradients at pixel centres, clips by
//! their area, layers by their exact bytes, and its work and memory.

use std::sync::atomic::AtomicBool;
use td_alloc::Budget;
use td_coverage::coverage::{Affine, ClipRect, Rasterizer, Region, Spans, Work, DEFAULT_FILL_WORK};
use td_pixels::Fitted;
use td_svg::{
    ClipShape, ClipUse, Drawing, GradientKind, Op, Options, Paint, Shape, Spread, Transform, Units,
};
use td_svg_paint::{paint, Error, MAX_EDGES};

const WORK: u64 = 1 << 32;
/// Work an op costs whatever it draws, and a clip shape; and a row of a
/// fill's region and of a stroke's.
const OP: u64 = 32;
const CLIP_SHAPE: u64 = 32;
const FILL_ROW: u64 = 1;
const STROKE_ROW: u64 = 5;

fn read(markup: &str) -> Drawing {
    td_svg::parse(markup, &Budget::new(64 << 20).unwrap(), Options::default()).unwrap()
}

fn drawn(drawing: &Drawing, width: usize, height: usize) -> Fitted {
    let term = Budget::new(256 << 20).unwrap();
    let mut work = WORK;
    let out = paint(
        drawing,
        width,
        height,
        &term,
        &mut work,
        &AtomicBool::new(false),
    )
    .unwrap();
    Fitted {
        width: out.width,
        height: out.height,
        bgra: out.bgra.clone(),
    }
}

fn draw(markup: &str, width: usize, height: usize) -> Fitted {
    drawn(&read(markup), width, height)
}

fn px(f: &Fitted, x: usize, y: usize) -> [u8; 4] {
    f.pixel(x, y).unwrap()
}

/// A document `width` by `height` px of user units, holding `body`.
fn svg(width: u32, height: u32, body: &str) -> String {
    format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='{width}' height='{height}' \
         viewBox='0 0 {width} {height}'>{body}</svg>"
    )
}

// ------------------------------------------------------- the reference

type P = (f64, f64);

fn affine(t: Transform) -> Affine {
    Affine {
        a: f64::from(t.a),
        b: f64::from(t.b),
        c: f64::from(t.c),
        d: f64::from(t.d),
        e: f64::from(t.e),
        f: f64::from(t.f),
    }
}

fn compose(o: Affine, i: Affine) -> Affine {
    Affine {
        a: o.a * i.a + o.c * i.b,
        b: o.b * i.a + o.d * i.b,
        c: o.a * i.c + o.c * i.d,
        d: o.b * i.c + o.d * i.d,
        e: o.a * i.e + o.c * i.f + o.e,
        f: o.b * i.e + o.d * i.f + o.f,
    }
}

fn map(m: &Affine, (x, y): P) -> P {
    (m.a * x + m.c * y + m.e, m.b * x + m.d * y + m.f)
}

thread_local! {
    /// The device points of every curve flattened, for `curved`.
    static CURVES: std::cell::RefCell<Vec<P>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// How finely the reference samples: each partly covered pixel by
/// `refine` by `refine` points, each curve in `chords` chords.
#[derive(Clone, Copy)]
struct Fineness {
    refine: usize,
    chords: u32,
}

const QUICK: Fineness = Fineness {
    refine: 64,
    chords: 32,
};

const FINE: Fineness = Fineness {
    refine: 64,
    chords: 256,
};

#[test]
fn inline_hits_follow_transforms_layers_clips_and_paint_order() {
    let markup = svg(
        20,
        12,
        "<defs><clipPath id='c'><circle cx='5' cy='5' r='4'/></clipPath></defs>\
         <rect width='18' height='10'/>\
         <g transform='translate(4 1)' opacity='.6'>\
         <rect width='10' height='10' fill='red' clip-path='url(#c)'/>\
         <rect width='10' height='10' fill='blue' pointer-events='none'/></g>\
         <path d='M 1 3 H 12' stroke='green' stroke-width='2'/>",
    );
    let drawing = read(&markup);
    let budget = Budget::new(32 << 20).unwrap();
    let mut work = WORK;
    let (picture, hits) = td_svg_paint::paint_onto_with_hits(
        &drawing,
        (40, 24),
        (20.0, 12.0),
        &budget,
        &mut work,
        &AtomicBool::new(false),
        Some(&budget),
    )
    .unwrap();
    assert_eq!(picture.bgra, drawn(&drawing, 40, 24).bgra);
    let hits = hits.unwrap();
    let at = |x, y| hits.at(x, y).map(core::num::NonZeroU16::get);
    assert_eq!(hits.target_count(), 9);
    assert_eq!(at(18, 12), Some(7));
    assert_eq!(at(9, 3), Some(5));
    assert_eq!(at(12, 6), Some(9));
    assert_eq!(at(38, 12), None);
    assert_eq!(at(40, 0), None);
    assert_eq!(at(0, usize::MAX), None);
}

#[test]
fn gradient_hits_follow_the_actual_outline_and_use() {
    let drawing = read(&svg(
        16,
        16,
        "<defs><linearGradient id='g'><stop stop-color='red'/>\
         <stop offset='1' stop-color='blue'/></linearGradient>\
         <path id='p' d='M0 0H12L0 12Z' fill='url(#g)'/></defs>\
         <use href='#p' x='2' y='2'/>",
    ));
    let budget = Budget::new(32 << 20).unwrap();
    let mut work = WORK;
    let (_, hits) = td_svg_paint::paint_onto_with_hits(
        &drawing,
        (16, 16),
        (16.0, 16.0),
        &budget,
        &mut work,
        &AtomicBool::new(false),
        Some(&budget),
    )
    .unwrap();
    let hits = hits.unwrap();
    assert_eq!(hits.at(4, 4).unwrap().get(), 7);
    assert_eq!(hits.at(12, 12), None);
    assert_eq!(hits.at(0, 0), None);
}

#[test]
fn hits_charge_the_clear_and_each_recorded_cell() {
    let drawing = read(&svg(
        16,
        10,
        "<rect width='16' height='10'/><rect width='16' height='10' pointer-events='none'/>",
    ));
    let budget = Budget::new(32 << 20).unwrap();
    let measure = |maps| {
        let mut left = WORK;
        let (_, hits) = td_svg_paint::paint_onto_with_hits(
            &drawing,
            (16, 10),
            (16., 10.),
            &budget,
            &mut left,
            &AtomicBool::new(false),
            maps,
        )
        .unwrap();
        (WORK - left, hits)
    };
    let (paint, no_hits) = measure(None);
    assert!(no_hits.is_none());
    let (both, hits) = measure(Some(&budget));
    assert_eq!(hits.unwrap().at(15, 9).unwrap().get(), 2);
    assert_eq!(both - paint, 2 * 16 * 10);
}

#[test]
fn a_large_hidpi_chart_keeps_exact_pointer_targets_within_its_budget() {
    let drawing = read(&svg(
        800,
        400,
        "<rect width='800' height='400'/><rect x='400' width='400' height='400' fill='blue'/>",
    ));
    let term = Budget::new(64 << 20).unwrap();
    let maps = Budget::new(4 << 20).unwrap();
    let mut work = WORK;
    let (_, hits) = td_svg_paint::paint_onto_with_hits(
        &drawing,
        (1600, 800),
        (800., 400.),
        &term,
        &mut work,
        &AtomicBool::new(false),
        Some(&maps),
    )
    .unwrap();
    let hits = hits.unwrap();
    assert_eq!(hits.at(799, 799).unwrap().get(), 2);
    assert_eq!(hits.at(800, 799).unwrap().get(), 3);
}

#[test]
fn transparent_layers_keep_the_target_below_and_restore_hits_on_pop() {
    let drawing = read(&svg(
        16,
        10,
        "<rect width='16' height='10'/>\
         <rect width='16' height='10' opacity='0'/>\
         <g opacity='0.001'><g opacity='.5'><rect width='8' height='10'/></g>\
         <rect x='8' width='8' height='10'/></g>\
         <rect width='16' height='10' opacity='0.001' fill='blue' stroke='red'/>\
         <rect x='14' width='2' height='10' fill='blue'/>",
    ));
    let budget = Budget::new(32 << 20).unwrap();
    let mut work = WORK;
    let (picture, hits) = td_svg_paint::paint_onto_with_hits(
        &drawing,
        (16, 10),
        (16., 10.),
        &budget,
        &mut work,
        &AtomicBool::new(false),
        Some(&budget),
    )
    .unwrap();
    assert_eq!(picture.bgra, drawn(&drawing, 16, 10).bgra);
    let hits = hits.unwrap();
    for x in [3, 10] {
        assert_eq!(hits.at(x, 5).unwrap().get(), 2);
    }
    assert_eq!(
        usize::from(hits.at(15, 5).unwrap().get()),
        hits.target_count()
    );
}

#[test]
fn empty_drawings_and_short_clear_budgets_skip_the_map() {
    let budget = Budget::new(32 << 20).unwrap();
    let paint = |body: &str, mut work| {
        let drawing = read(&svg(128, 128, body));
        let (painted, hits) = td_svg_paint::paint_onto_with_hits(
            &drawing,
            (128, 128),
            (128., 128.),
            &budget,
            &mut work,
            &AtomicBool::new(false),
            Some(&budget),
        )
        .unwrap();
        assert_eq!(painted.bgra, drawn(&drawing, 128, 128).bgra);
        assert!(hits.is_none());
    };
    paint("<rect width='2' height='2'/>", 128 * 128 + 4096);
    paint("", WORK);
}

#[test]
fn hit_storage_is_optional_bounded_and_released_on_failure() {
    let markup = svg(32, 32, "<rect width='32' height='32'/>");
    let drawing = read(&markup);
    let term = Budget::new(64 << 20).unwrap();
    let small = Budget::new(1024).unwrap();
    let budget = Budget::new(4 << 20).unwrap();
    let start = budget.used();
    let run = |drawing, side: usize, maps: &Budget, mut work, cancel| {
        td_svg_paint::paint_onto_with_hits(
            drawing,
            (side, side),
            (32., 32.),
            &term,
            &mut work,
            &AtomicBool::new(cancel),
            Some(maps),
        )
    };
    assert!(run(&drawing, 32, &small, WORK, false).unwrap().1.is_none());
    assert!(run(&drawing, 1500, &budget, WORK, false)
        .unwrap()
        .1
        .is_none());
    let image = td_svg::parse(
        &markup,
        &term,
        Options {
            image: true,
            ..Options::default()
        },
    )
    .unwrap();
    assert!(run(&image, 32, &budget, WORK, false).unwrap().1.is_none());
    assert!(matches!(
        run(&drawing, 32, &budget, WORK, true),
        Err(Error::Cancelled)
    ));
    assert!(matches!(
        run(&drawing, 32, &budget, 2048, false),
        Err(Error::Work)
    ));
    assert_eq!(budget.used(), start);
    let (_, hits) = run(&drawing, 32, &budget, WORK, false).unwrap();
    assert!(hits.is_some());
    assert!(budget.used() >= start + 2 * 32 * 32);
    drop(hits);
    assert_eq!(budget.used(), start);
}

/// A path's subpaths flattened to polygons in device space, each curve
/// in `chords` chords, its points kept in `CURVES`.
fn polygons(drawing: &Drawing, span: td_svg::Span, m: &Affine, chords: u32) -> Vec<Vec<P>> {
    let mut out: Vec<Vec<P>> = vec![];
    let mut at = (0.0, 0.0);
    let wide = |p: (f32, f32)| (f64::from(p.0), f64::from(p.1));
    for segment in drawing.segments(span) {
        match *segment {
            td_svg::Segment::Move(p) => {
                at = wide(p);
                out.push(vec![map(m, at)]);
            }
            td_svg::Segment::Line(p) => {
                at = wide(p);
                out.last_mut().unwrap().push(map(m, at));
            }
            td_svg::Segment::Quad(c, p) => {
                let (c, p) = (wide(c), wide(p));
                for i in 1..=chords {
                    let t = f64::from(i) / f64::from(chords);
                    let u = 1.0 - t;
                    let q = (
                        u * u * at.0 + 2.0 * u * t * c.0 + t * t * p.0,
                        u * u * at.1 + 2.0 * u * t * c.1 + t * t * p.1,
                    );
                    out.last_mut().unwrap().push(map(m, q));
                    CURVES.with(|c| c.borrow_mut().push(map(m, q)));
                }
                at = p;
            }
            td_svg::Segment::Cubic(c1, c2, p) => {
                let (c1, c2, p) = (wide(c1), wide(c2), wide(p));
                for i in 1..=chords {
                    let t = f64::from(i) / f64::from(chords);
                    let u = 1.0 - t;
                    let (a, b, c, d) = (u * u * u, 3.0 * u * u * t, 3.0 * u * t * t, t * t * t);
                    let q = (
                        a * at.0 + b * c1.0 + c * c2.0 + d * p.0,
                        a * at.1 + b * c1.1 + c * c2.1 + d * p.1,
                    );
                    out.last_mut().unwrap().push(map(m, q));
                    CURVES.with(|c| c.borrow_mut().push(map(m, q)));
                }
                at = p;
            }
            td_svg::Segment::Close => {
                if let Some(first) = out.last().and_then(|p| p.first()).copied() {
                    let start = first;
                    out.push(vec![start]);
                }
            }
        }
    }
    out
}

/// Whether `p` is inside the polygons by `evenodd` or nonzero.
fn inside(polygons: &[Vec<P>], evenodd: bool, (x, y): P) -> bool {
    let mut winding = 0i32;
    for polygon in polygons {
        let n = polygon.len();
        for i in 0..n {
            let (a, b) = (polygon[i], polygon[(i + 1) % n]);
            if (a.1 <= y) != (b.1 <= y) {
                let t = (y - a.1) / (b.1 - a.1);
                if a.0 + t * (b.0 - a.0) > x {
                    winding += if b.1 > a.1 { 1 } else { -1 };
                }
            }
        }
    }
    if evenodd {
        winding % 2 != 0
    } else {
        winding != 0
    }
}

/// A gradient's straight BGRA at device `p`, by its own formulas: the
/// linear projection, and the radial t found by bisection on the focal
/// side (the focal circle within the end circle).
fn gradient_at(drawing: &Drawing, index: u32, bounds: td_svg::Rect, m: &Affine, p: P) -> [f64; 4] {
    let g = drawing.gradient(index).unwrap();
    let mut space = *m;
    if g.units == Units::ObjectBoundingBox {
        let unit = Affine {
            a: f64::from(bounds.width),
            b: 0.0,
            c: 0.0,
            d: f64::from(bounds.height),
            e: f64::from(bounds.x),
            f: f64::from(bounds.y),
        };
        space = compose(space, unit);
    }
    let full = compose(space, affine(g.transform));
    let det = full.a * full.d - full.b * full.c;
    let back = Affine {
        a: full.d / det,
        b: -full.b / det,
        c: -full.c / det,
        d: full.a / det,
        e: (full.c * full.f - full.d * full.e) / det,
        f: (full.b * full.e - full.a * full.f) / det,
    };
    let q = map(&back, p);
    let t = match g.kind {
        GradientKind::Linear { x1, y1, x2, y2 } => {
            let (x1, y1, x2, y2) = (f64::from(x1), f64::from(y1), f64::from(x2), f64::from(y2));
            let (dx, dy) = (x2 - x1, y2 - y1);
            ((q.0 - x1) * dx + (q.1 - y1) * dy) / (dx * dx + dy * dy)
        }
        GradientKind::Radial {
            cx,
            cy,
            r,
            fx,
            fy,
            fr,
        } => {
            let (cx, cy, r) = (f64::from(cx), f64::from(cy), f64::from(r));
            let (fx, fy, fr) = (f64::from(fx), f64::from(fy), f64::from(fr));
            // |q - c(t)| - r(t) falls as t grows, for a focal circle inside.
            let gap = |t: f64| {
                let (x, y) = (fx + t * (cx - fx), fy + t * (cy - fy));
                (q.0 - x).hypot(q.1 - y) - (fr + t * (r - fr))
            };
            let (mut lo, mut hi) = (-1e6, 1e6);
            for _ in 0..200 {
                let mid = (lo + hi) / 2.0;
                if gap(mid) > 0.0 {
                    lo = mid;
                } else {
                    hi = mid;
                }
            }
            (lo + hi) / 2.0
        }
    };
    let t = match g.spread {
        Spread::Pad => t.clamp(0.0, 1.0),
        Spread::Repeat => t - t.floor(),
        Spread::Reflect => {
            let m = t.rem_euclid(2.0);
            if m > 1.0 {
                2.0 - m
            } else {
                m
            }
        }
    };
    let stops = drawing.stops(g.stops);
    let c = |s: &td_svg::Stop| {
        [
            f64::from(s.color.blue),
            f64::from(s.color.green),
            f64::from(s.color.red),
            f64::from(s.color.alpha),
        ]
    };
    let first = stops.first().unwrap();
    let last = stops.last().unwrap();
    if t <= f64::from(first.offset) {
        return c(first);
    }
    if t >= f64::from(last.offset) {
        return c(last);
    }
    for pair in stops.windows(2) {
        let (a, b) = (f64::from(pair[0].offset), f64::from(pair[1].offset));
        if t >= a && t < b {
            let f = (t - a) / (b - a);
            let (ca, cb) = (c(&pair[0]), c(&pair[1]));
            return [0, 1, 2, 3].map(|i| ca[i] + (cb[i] - ca[i]) * f);
        }
    }
    c(last)
}

/// The share of `n` by `n` samples of device pixel (x, y) inside.
fn share(n: usize, x: usize, y: usize, inside: impl Fn(P) -> bool) -> f64 {
    let mut hits = 0;
    for j in 0..n {
        for i in 0..n {
            let p = (
                x as f64 + (i as f64 + 0.5) / n as f64,
                y as f64 + (j as f64 + 0.5) / n as f64,
            );
            if inside(p) {
                hits += 1;
            }
        }
    }
    f64::from(hits) / (n * n) as f64
}

/// The drawing's fills painted in f64: each pixel's coverage of a shape
/// within its clips whole or none where a lattice of its sixteenths, its
/// sides included, agrees, else from 64 by 64 samples (curves
/// in 256 chords, clips' shapes united and their uses intersected), its
/// paint at the pixel's centre, composited premultiplied without
/// rounding, layers at their opacity. Strokes are not drawn: the
/// drawings it is given have none.
fn reference(drawing: &Drawing, width: usize, height: usize, fine: Fineness) -> Vec<[f64; 4]> {
    let fit = affine(drawing.fit(width as f32, height as f32).unwrap());
    let mut stack: Vec<(Vec<[f64; 4]>, f64)> = vec![(vec![[0.0; 4]; width * height], 1.0)];
    for op in drawing.ops() {
        match op {
            Op::Push { opacity, .. } => {
                stack.push((vec![[0.0; 4]; width * height], f64::from(*opacity)));
            }
            Op::Pop => {
                let (layer, opacity) = stack.pop().unwrap();
                let target = &mut stack.last_mut().unwrap().0;
                for (d, s) in target.iter_mut().zip(layer) {
                    let s = s.map(|c| c * opacity);
                    for i in 0..4 {
                        d[i] = s[i] + d[i] * (1.0 - s[3]);
                    }
                }
            }
            Op::Shape(shape) => {
                assert!(shape.stroke.is_none());
                let Some(fill) = shape.fill else { continue };
                let m = compose(fit, affine(shape.transform));
                let path = polygons(drawing, shape.path, &m, fine.chords);
                // The pixels the path's polygons reach, a pixel about.
                let (mut lo, mut hi) = (
                    (f64::INFINITY, f64::INFINITY),
                    (f64::NEG_INFINITY, f64::NEG_INFINITY),
                );
                for &(x, y) in path.iter().flatten() {
                    lo = (lo.0.min(x), lo.1.min(y));
                    hi = (hi.0.max(x), hi.1.max(y));
                }
                let xs = (lo.0.floor().max(0.0) as usize)
                    ..((hi.0.ceil() + 1.0).clamp(0.0, width as f64) as usize);
                let ys = (lo.1.floor().max(0.0) as usize)
                    ..((hi.1.ceil() + 1.0).clamp(0.0, height as f64) as usize);
                let evenodd = fill.rule == td_svg::FillRule::EvenOdd;
                let clips: Vec<Vec<(Vec<Vec<P>>, bool)>> = drawing
                    .clip_uses(shape.clip)
                    .iter()
                    .map(|u: &ClipUse| {
                        let clip = drawing.clip(u.clip).unwrap();
                        let mut base = compose(fit, affine(u.transform));
                        base = compose(base, affine(clip.transform));
                        if clip.units == Units::ObjectBoundingBox {
                            let b = u.bounds;
                            let unit = Affine {
                                a: f64::from(b.width),
                                b: 0.0,
                                c: 0.0,
                                d: f64::from(b.height),
                                e: f64::from(b.x),
                                f: f64::from(b.y),
                            };
                            base = compose(base, unit);
                        }
                        drawing
                            .clip_shapes(clip.shapes)
                            .iter()
                            .map(|s| {
                                let m = compose(base, affine(s.transform));
                                (
                                    polygons(drawing, s.path, &m, fine.chords),
                                    s.rule == td_svg::FillRule::EvenOdd,
                                )
                            })
                            .collect()
                    })
                    .collect();
                let opacity = f64::from(fill.opacity) * f64::from(shape.opacity);
                let target = &mut stack.last_mut().unwrap().0;
                for y in ys.clone() {
                    for x in xs.clone() {
                        let within = |p: P| {
                            inside(&path, evenodd, p)
                                && clips
                                    .iter()
                                    .all(|u| u.iter().any(|(poly, eo)| inside(poly, *eo, p)))
                        };
                        // Whole or none only where the 17 by 17 lattice
                        // of its sixteenths, its sides included, agrees:
                        // an edge within a sample of a side is partial.
                        let first = within((x as f64, y as f64));
                        let uniform = (0..=16).all(|j| {
                            (0..=16).all(|i| {
                                let p = (x as f64 + i as f64 / 16.0, y as f64 + j as f64 / 16.0);
                                within(p) == first
                            })
                        });
                        let cover = match (uniform, first) {
                            (true, true) => 1.0,
                            (true, false) => 0.0,
                            (false, _) => share(fine.refine, x, y, within),
                        };
                        if cover == 0.0 {
                            continue;
                        }
                        let centre = (x as f64 + 0.5, y as f64 + 0.5);
                        let straight = match fill.paint {
                            Paint::Color(c) => [
                                f64::from(c.blue),
                                f64::from(c.green),
                                f64::from(c.red),
                                f64::from(c.alpha),
                            ],
                            Paint::Gradient(i) => gradient_at(drawing, i, shape.bounds, &m, centre),
                        };
                        let a = straight[3] / 255.0 * cover * opacity;
                        let src = [
                            straight[0] / 255.0 * a,
                            straight[1] / 255.0 * a,
                            straight[2] / 255.0 * a,
                            a,
                        ];
                        let d = &mut target[y * width + x];
                        for i in 0..4 {
                            d[i] = src[i] + d[i] * (1.0 - a);
                        }
                    }
                }
            }
        }
    }
    stack.pop().unwrap().0
}

/// The pixels within a pixel of a curve the reference flattened.
fn curved(size: usize) -> Vec<bool> {
    let mut out = vec![false; size * size];
    CURVES.with(|c| {
        for &(x, y) in c.borrow().iter() {
            for dy in -1..=1 {
                for dx in -1..=1 {
                    let (px, py) = (x.floor() as i64 + dx, y.floor() as i64 + dy);
                    if (0..size as i64).contains(&px) && (0..size as i64).contains(&py) {
                        out[py as usize * size + px as usize] = true;
                    }
                }
            }
        }
        c.borrow_mut().clear();
    });
    out
}

/// td-coverage flattens a curve to within a thirty-second of a pixel, which
/// moves the coverage of a pixel it crosses by at most √2/32 of its
/// area, 11.3 levels (8.0 the most these drawings read, at 61 pixels).
const FLATTENED: f64 = 12.0;

/// Every pixel within `within` levels of the reference, those a curve
/// passes within `FLATTENED`; the most off either way.
fn against_reference(markup: &str, size: usize, within: f64, fine: Fineness) -> (f64, f64) {
    let drawing = read(markup);
    let got = drawn(&drawing, size, size);
    CURVES.with(|c| c.borrow_mut().clear());
    let want = reference(&drawing, size, size, fine);
    let curved = curved(size);
    let (mut most, mut most_curved) = (0.0f64, 0.0f64);
    for y in 0..size {
        for x in 0..size {
            let g = px(&got, x, y);
            let on_curve = curved[y * size + x];
            let within = if on_curve { FLATTENED } else { within };
            for i in 0..4 {
                let off = (f64::from(g[i]) - want[y * size + x][i] * 255.0).abs();
                if on_curve {
                    most_curved = most_curved.max(off);
                } else {
                    most = most.max(off);
                }
                assert!(
                    off <= within,
                    "({x},{y}) channel {i}: {} against {:.2}\n{markup}",
                    g[i],
                    want[y * size + x][i] * 255.0
                );
            }
        }
    }
    (most, most_curved)
}

/// Drawings of fills, opacities, transforms, a fitted viewBox,
/// gradients, a clip and a layer.
const SCENES: &[&str] = &[
        // Overlapping fills, an opacity, a rotated group, a curve and an
        // even-odd ring (no path crosses itself: td-coverage folds a crossing
        // within one pixel as its accumulated area, not exactly), under a
        // viewBox scaled by 2.
        "<svg xmlns='http://www.w3.org/2000/svg' width='24' height='24' viewBox='0 0 24 24'>\
         <rect x='2.3' y='3.1' width='12.6' height='9.2' fill='#3070c0'/>\
         <circle cx='14' cy='12' r='7.3' fill='#e04020' fill-opacity='0.6'/>\
         <g transform='rotate(17 12 12)'><rect x='5' y='15' width='9' height='4' fill='#20a050'/></g>\
         <path d='M3 22 C 8 14, 16 26, 22 18 L22 23 L3 23 Z' fill='#806000' opacity='0.8'/>\
         <path d='M1.5 13.5 H10.2 V22.7 H1.5 Z M3.6 15.8 H8.1 V20.3 H3.6 Z' fill='#202020' \
         fill-rule='evenodd'/></svg>",
        // A viewBox fitted with its aspect kept, at the bottom left.
        "<svg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 30 10' \
         preserveAspectRatio='xMinYMax meet'>\
         <ellipse cx='15' cy='5' rx='14' ry='4.5' fill='#5050ff'/></svg>",
        // A gradient on an ellipse: linear in its box, radial in user space.
        "<svg xmlns='http://www.w3.org/2000/svg' width='24' height='24' viewBox='0 0 24 24'>\
         <defs><linearGradient id='l' x1='0.1' y1='0.2' x2='0.8' y2='0.9'>\
         <stop offset='0' stop-color='#ff0000'/><stop offset='0.4' stop-color='#00ff00' stop-opacity='0.5'/>\
         <stop offset='1' stop-color='#0000ff'/></linearGradient>\
         <radialGradient id='r' gradientUnits='userSpaceOnUse' cx='12' cy='12' r='9' fx='9' fy='10' fr='1' spreadMethod='reflect'>\
         <stop offset='0' stop-color='#ffff00'/><stop offset='1' stop-color='#000080'/></radialGradient></defs>\
         <ellipse cx='8' cy='10' rx='7' ry='6' fill='url(#l)'/>\
         <rect x='10' y='10' width='13' height='13' fill='url(#r)' fill-opacity='0.7'/></svg>",
        // A circle clipping a full rectangle, and a group's layer.
        "<svg xmlns='http://www.w3.org/2000/svg' width='24' height='24' viewBox='0 0 24 24'>\
         <clipPath id='c'><circle cx='12' cy='12' r='8.4'/></clipPath>\
         <rect width='24' height='24' fill='#40a0a0' clip-path='url(#c)'/>\
         <g opacity='0.5'><rect x='3' y='3' width='10' height='10' fill='#ff0000'/>\
         <rect x='8' y='8' width='10' height='10' fill='#0000ff'/></g></svg>",
        // Rectangle clips at fractional edges (in 64ths, where the
        // reference's samples fall exactly): a shape on them, one within a
        // pixel, a nested pair meeting, and a turned one, masked.
        "<svg xmlns='http://www.w3.org/2000/svg' width='24' height='24' viewBox='0 0 24 24'>\
         <clipPath id='r'><rect x='3.375' y='2.625' width='15.5' height='11.75'/></clipPath>\
         <clipPath id='s'><rect x='6.25' y='9.375' width='14.375' height='12.25'/></clipPath>\
         <clipPath id='t'><rect x='5' y='5' width='12' height='12' transform='rotate(20 12 12)'/>\
         </clipPath>\
         <rect x='3.375' y='2.625' width='15.5' height='11.75' fill='#3070c0' clip-path='url(#r)'/>\
         <rect x='3.5' y='2.125' width='15.125' height='12.5' fill='#e04020' fill-opacity='0.6' \
         clip-path='url(#r)'/>\
         <g clip-path='url(#r)'><circle cx='13' cy='13' r='8.2' fill='#20a050' \
         clip-path='url(#s)'/></g>\
         <rect width='24' height='24' fill='#806000' fill-opacity='0.5' clip-path='url(#t)'/></svg>",
        // Windings of 2 and 3 cut by a rectangle clip and by a nested
        // viewport, each at fractional edges: an even-odd path of three
        // nested squares, and a frame whose hole covers half a viewport.
        "<svg xmlns='http://www.w3.org/2000/svg' width='24' height='24' viewBox='0 0 24 24'>\
         <clipPath id='e'><rect x='4.375' y='3.625' width='14.5' height='9.75'/></clipPath>\
         <path d='M2 2H20V16H2Z M3 3H19V15H3Z M6 5H15V12H6Z' fill='#3070c0' \
         fill-rule='evenodd' clip-path='url(#e)'/>\
         <svg x='3.5' y='14.25' width='17.125' height='8.5'>\
         <path d='M-3 -3H20V12H-3Z M-2 -2H8.25V11H-2Z' fill='#e04020' fill-rule='evenodd'/>\
         </svg></svg>",
];

#[test]
fn drawings_match_the_reference_painter_within_two_levels() {
    for scene in SCENES {
        let (most, curved) = against_reference(scene, 24, 2.0, QUICK);
        println!("{most:.2} off the curves, {curved:.2} on them");
    }
}

/// Twice and at a fractional scale, more finely sampled: within 3 levels,
/// where up to five translucent fills over one another each round by
/// half a level (2.3 the most read, at 61 pixels).
#[test]
#[ignore = "long: run with --release"]
fn drawings_match_the_reference_painter_within_three_levels_long() {
    for scene in SCENES {
        for size in [48, 61] {
            let (most, curved) = against_reference(scene, size, 3.0, FINE);
            println!("{size}: {most:.2} off the curves, {curved:.2} on them");
        }
    }
}

// --------------------------------------------------------- gradients

/// The BGRA the painter's rounding makes of a straight color at full
/// cover: each channel rounded, then premultiplied, rounded.
fn premultiplied(c: [f64; 4]) -> [u8; 4] {
    let a = c[3].round();
    [0, 1, 2, 3].map(|i| {
        if i == 3 {
            a as u8
        } else {
            (c[i].round() * a / 255.0).round() as u8
        }
    })
}

/// A gradient filling a 64 by 8 rectangle, every pixel within a level
/// of its formula at the pixel's centre.
fn assert_gradient(defs: &str, expect: impl Fn(f64, f64) -> [f64; 4]) {
    assert_gradient_in(&svg(64, 8, ""), 64, defs, expect);
}

/// The same within the document `open` makes, its rectangle `width`
/// user units wide.
fn assert_gradient_in(open: &str, width: u32, defs: &str, expect: impl Fn(f64, f64) -> [f64; 4]) {
    let markup = open.replace(
        "</svg>",
        &format!("<defs>{defs}</defs><rect width='{width}' height='8' fill='url(#g)'/></svg>"),
    );
    let got = draw(&markup, 64, 8);
    for y in 0..8 {
        for x in 0..64 {
            let want = premultiplied(expect(x as f64 + 0.5, y as f64 + 0.5));
            let g = px(&got, x, y);
            for i in 0..4 {
                assert!(
                    g[i].abs_diff(want[i]) <= 1,
                    "({x},{y}): {g:?} against {want:?}\n{defs}"
                );
            }
        }
    }
}

/// Black to white, opaque, between offsets 0 and 1 at `t`.
fn grey(t: f64) -> [f64; 4] {
    let v = 255.0 * t;
    [v, v, v, 255.0]
}

const BLACK_WHITE: &str =
    "<stop offset='0' stop-color='black'/><stop offset='1' stop-color='white'/>";

#[test]
fn a_linear_gradient_pads_reflects_and_repeats_past_its_vector() {
    // From x = 16 to 32 in user space: t = (x - 16) / 16.
    for (spread, wrap) in [
        ("pad", (|t: f64| t.clamp(0.0, 1.0)) as fn(f64) -> f64),
        ("reflect", |t: f64| {
            let m = t.rem_euclid(2.0);
            if m > 1.0 {
                2.0 - m
            } else {
                m
            }
        }),
        ("repeat", |t: f64| t - t.floor()),
    ] {
        let defs = format!(
            "<linearGradient id='g' gradientUnits='userSpaceOnUse' x1='16' y1='0' x2='32' y2='0' \
             spreadMethod='{spread}'>{BLACK_WHITE}</linearGradient>"
        );
        assert_gradient(&defs, |x, _| grey(wrap((x - 16.0) / 16.0)));
    }
}

#[test]
fn a_gradient_transform_and_the_bounding_box_place_the_vector() {
    // In the rectangle's box (64 by 8), x1 = 0.25 to x2 = 0.5: t = (x -
    // 16) / 16; skewed by 45°, x is less y.
    let defs = format!(
        "<linearGradient id='g' x1='0.25' y1='0' x2='0.5' y2='0'>{BLACK_WHITE}</linearGradient>"
    );
    assert_gradient(&defs, |x, _| grey(((x - 16.0) / 16.0).clamp(0.0, 1.0)));
    let defs = format!(
        "<linearGradient id='g' gradientUnits='userSpaceOnUse' x1='16' y1='0' x2='32' y2='0' \
         gradientTransform='skewX(45)'>{BLACK_WHITE}</linearGradient>"
    );
    assert_gradient(&defs, |x, y| grey(((x - y - 16.0) / 16.0).clamp(0.0, 1.0)));
    // Under a fit that stretches x by 2 (and so does not commute with
    // the skew), from user x 8 to 16: t = (x / 2 - y - 8) / 8. The skew
    // applied in the device's space instead would make it (x - y - 16) /
    // 16.
    let stretched = "<svg xmlns='http://www.w3.org/2000/svg' width='64' height='8' \
                     viewBox='0 0 32 8' preserveAspectRatio='none'></svg>";
    let defs = format!(
        "<linearGradient id='g' gradientUnits='userSpaceOnUse' x1='8' y1='0' x2='16' y2='0' \
         gradientTransform='skewX(45)'>{BLACK_WHITE}</linearGradient>"
    );
    assert_gradient_in(stretched, 32, &defs, |x, y| {
        grey(((x - 2.0 * y - 16.0) / 16.0).clamp(0.0, 1.0))
    });
}

/// t for a radial gradient by the two-point cone, solved outright: the
/// largest root with a radius not negative; with the focal circle on
/// the end circle's edge (to a millionth), the one root of the line.
fn cone(p: (f64, f64), c: (f64, f64, f64), f: (f64, f64, f64)) -> Option<f64> {
    let (cdx, cdy, dr) = (c.0 - f.0, c.1 - f.1, c.2 - f.2);
    let (pdx, pdy) = (p.0 - f.0, p.1 - f.1);
    let a = cdx * cdx + cdy * cdy - dr * dr;
    let b = pdx * cdx + pdy * cdy + f.2 * dr;
    let cc = pdx * pdx + pdy * pdy - f.2 * f.2;
    if a.abs() <= 1e-6 * (cdx * cdx + cdy * cdy + dr * dr) {
        let t = cc / (2.0 * b);
        return (b != 0.0 && f.2 + t * dr >= 0.0).then_some(t);
    }
    let disc = b * b - a * cc;
    if disc < 0.0 {
        return None;
    }
    let mut roots = [(b + disc.sqrt()) / a, (b - disc.sqrt()) / a];
    roots.sort_by(|x, y| y.total_cmp(x));
    roots.into_iter().find(|t| f.2 + t * dr >= 0.0)
}

#[test]
fn a_radial_gradient_runs_from_its_focal_circle_to_its_end_circle() {
    // The focal point inside, a focal radius, and a focal point outside
    // the end circle, where what the cone misses is transparent, its
    // mirror (where the radius would be negative, left of x = 10)
    // included.
    for (attributes, c, f) in [
        (
            "cx='32' cy='4' r='20' fx='26' fy='3'",
            (32.0, 4.0, 20.0),
            (26.0, 3.0, 0.0),
        ),
        (
            "cx='32' cy='4' r='20' fx='30' fy='5' fr='5'",
            (32.0, 4.0, 20.0),
            (30.0, 5.0, 5.0),
        ),
        (
            "cx='50' cy='4' r='4' fx='30' fy='4' fr='2'",
            (50.0, 4.0, 4.0),
            (30.0, 4.0, 2.0),
        ),
    ] {
        let defs = format!(
            "<radialGradient id='g' gradientUnits='userSpaceOnUse' {attributes}>{BLACK_WHITE}\
             </radialGradient>"
        );
        assert_gradient(&defs, |x, y| match cone((x, y), c, f) {
            Some(t) => grey(t.clamp(0.0, 1.0)),
            None => [0.0; 4],
        });
    }
}

#[test]
fn a_focal_point_on_the_end_circle_is_one_root() {
    // In the box (64 by 8): the focal point at 0.1, the end circle of
    // radius 0.7 about 0.8, so their gap is the radius as f32 reads it,
    // not exactly. t is then the line's one root, a smooth gradient.
    let defs = format!(
        "<radialGradient id='g' cx='0.8' cy='0.5' r='0.7' fx='0.1' fy='0.5'>{BLACK_WHITE}\
         </radialGradient>"
    );
    let unit = |x: f64, y: f64| (x / 64.0, y / 8.0);
    assert_gradient(&defs, |x, y| {
        let c = (f64::from(0.8f32), 0.5, f64::from(0.7f32));
        match cone(unit(x, y), c, (f64::from(0.1f32), 0.5, 0.0)) {
            Some(t) => grey(t.clamp(0.0, 1.0)),
            None => [0.0; 4],
        }
    });
    // Half way along, a grey: not the last stop's white flat.
    let got = draw(
        &svg(
            64,
            8,
            &format!("<defs>{defs}</defs><rect width='64' height='8' fill='url(#g)'/>"),
        ),
        64,
        8,
    );
    assert!(
        (1..255).contains(&px(&got, 24, 4)[0]),
        "{:?}",
        px(&got, 24, 4)
    );
    // A focal circle equal to the end circle about one centre is no cone
    // at all: nothing is painted (canvas's rule).
    let defs = format!(
        "<radialGradient id='g' gradientUnits='userSpaceOnUse' cx='32' cy='4' r='3' fr='3'>\
         {BLACK_WHITE}</radialGradient>"
    );
    assert_gradient(&defs, |_, _| [0.0; 4]);
}

#[test]
fn on_the_end_circle_is_to_f32s_reading_relative_to_the_circles() {
    // In user space, at a scale an absolute tolerance would not keep: on
    // the circle as f32 reads 32.3 - 11.6 and 20.7 (a gap of 10⁻⁷ of the
    // parts), one root, nothing behind the focal point; off it by 10⁻⁴
    // and by 3·10⁻⁶ of them, two, the far one past the end circle there.
    for (cx, r, fx, behind) in [
        (32.3f32, 20.7f32, 11.6f32, 0),
        (32.0, 20.0, 12.002, 255),
        (32.0, 20.0, 12.00006, 255),
    ] {
        let defs = format!(
            "<radialGradient id='g' gradientUnits='userSpaceOnUse' cx='{cx}' cy='4' r='{r}' \
             fx='{fx}'>{BLACK_WHITE}</radialGradient>"
        );
        let c = (f64::from(cx), 4.0, f64::from(r));
        let f = (f64::from(fx), 4.0, 0.0);
        assert_gradient(&defs, |x, y| match cone((x, y), c, f) {
            Some(t) => grey(t.clamp(0.0, 1.0)),
            None => [0.0; 4],
        });
        let got = draw(
            &svg(
                64,
                8,
                &format!("<defs>{defs}</defs><rect width='64' height='8' fill='url(#g)'/>"),
            ),
            64,
            8,
        );
        assert_eq!(px(&got, 4, 4)[3], behind, "{defs}");
    }
}

#[test]
fn stops_interpolate_straight_and_a_repeated_offset_steps() {
    // Opaque red to transparent blue: halfway is half purple at half
    // alpha, not red premultiplied at half; at a repeated offset the
    // color steps, and exactly at it (column 32's centre, t = 32.5 / 65)
    // is the later stop's.
    let defs = "<linearGradient id='g' gradientUnits='userSpaceOnUse' x1='0' y1='0' x2='65' y2='0'>\
                <stop offset='0' stop-color='red'/><stop offset='0.5' stop-color='blue' stop-opacity='0'/>\
                <stop offset='0.5' stop-color='lime'/><stop offset='1' stop-color='lime'/></linearGradient>";
    assert_gradient(defs, |x, _| {
        let t = x / 65.0;
        if t < 0.5 {
            let f = t / 0.5;
            [255.0 * f, 0.0, 255.0 * (1.0 - f), 255.0 * (1.0 - f)]
        } else {
            [0.0, 255.0, 0.0, 255.0]
        }
    });
}

// -------------------------------------------------------------- clips

/// The share of device pixel (x, y) within [left, right) by [top,
/// bottom).
fn overlap(x: usize, y: usize, (left, top, right, bottom): (f64, f64, f64, f64)) -> f64 {
    let span = |lo: f64, hi: f64, at: f64| (hi.min(at + 1.0) - lo.max(at)).max(0.0);
    span(left, right, x as f64) * span(top, bottom, y as f64)
}

/// Every pixel's alpha within a level of `want`'s share of 255.
fn assert_alpha(got: &Fitted, want: impl Fn(usize, usize) -> f64) {
    for y in 0..got.height {
        for x in 0..got.width {
            let a = px(got, x, y)[3];
            let w = (want(x, y) * 255.0).round() as u8;
            assert!(a.abs_diff(w) <= 1, "({x},{y}): {a} against {w}");
        }
    }
}

#[test]
fn a_rectangle_clipped_by_a_rectangle_covers_their_overlap() {
    let got = draw(
        &svg(
            16,
            16,
            "<clipPath id='c'><rect x='3.25' y='2.5' width='7.5' height='9.75'/></clipPath>\
             <rect width='16' height='16' fill='black' clip-path='url(#c)'/>",
        ),
        16,
        16,
    );
    assert_alpha(&got, |x, y| overlap(x, y, (3.25, 2.5, 10.75, 12.25)));
}

/// A rectangle drawn with a fifth corner half way along its top: not
/// read as a rectangle, so a clip of it is masked.
fn five_cornered(left: f64, top: f64, right: f64, bottom: f64) -> String {
    let middle = (left + right) / 2.0;
    format!("<path d='M{left} {top}H{middle}H{right}V{bottom}H{left}Z'/>")
}

#[test]
fn a_rectangle_clip_is_exact_where_a_shape_meets_or_nears_its_edges() {
    // A shape on the clip's own edges, and one within a pixel of each
    // (inside it across, past it up and down): the area of the shape
    // within the clip. Through a mask, the shared edges' cells read the
    // cover times the mask, the overlap squared.
    let clip = (2.3, 1.6, 9.7, 6.2);
    let rect = "<rect x='2.3' y='1.6' width='7.4' height='4.6'/>";
    for (shape, within) in [
        (
            "<rect x='2.3' y='1.6' width='7.4' height='4.6'",
            (2.3, 1.6, 9.7, 6.2),
        ),
        (
            "<rect x='2.6' y='1.2' width='6.8' height='5.4'",
            (2.6, 1.6, 9.4, 6.2),
        ),
    ] {
        let markup = |clip: &str| {
            svg(
                12,
                8,
                &format!(
                    "<clipPath id='c'>{clip}</clipPath>{shape} fill='black' clip-path='url(#c)'/>"
                ),
            )
        };
        assert_alpha(&draw(&markup(rect), 12, 8), |x, y| overlap(x, y, within));
        if within == clip {
            let masked = draw(&markup(&five_cornered(2.3, 1.6, 9.7, 6.2)), 12, 8);
            let edge = overlap(2, 3, clip);
            let squared = (edge * edge * 255.0).round() as u8;
            assert!(px(&masked, 2, 3)[3].abs_diff(squared) <= 1);
        }
    }
}

#[test]
fn rectangle_clips_meet_exactly_and_nothing_where_they_do_not() {
    // A group's and the shape's own, at fractional edges: 4.3 to 12.4.
    let nested = |a: &str, c: &str| {
        svg(
            16,
            8,
            &format!(
                "<clipPath id='a'>{a}</clipPath><clipPath id='c'>{c}</clipPath>\
                 <g clip-path='url(#a)'><rect width='16' height='8' fill='black' \
                 clip-path='url(#c)'/></g>"
            ),
        )
    };
    let got = draw(
        &nested(
            "<rect y='0.5' width='12.4' height='8'/>",
            "<rect x='4.3' width='12' height='7.25'/>",
        ),
        16,
        8,
    );
    assert_alpha(&got, |x, y| overlap(x, y, (4.3, 0.5, 12.4, 7.25)));
    // Apart, and one of no area (a path: td-svg drops a rect of none):
    // nothing, nor any fill's work, but the op's and each use's shape.
    let alone = spent(&svg(16, 8, ""), 16, 8);
    for (a, c) in [
        (
            "<rect width='6' height='8'/>",
            "<rect x='8' width='8' height='8'/>",
        ),
        ("<rect width='16' height='8'/>", "<path d='M3 0H3V8H3Z'/>"),
    ] {
        assert!(draw(&nested(a, c), 16, 8).bgra.iter().all(|&b| b == 0));
        let ops = read(&nested(a, c)).ops().len() as u64;
        assert_eq!(
            spent(&nested(a, c), 16, 8),
            alone + ops * OP + 2 * (CLIP_SHAPE + 5)
        );
    }
}

#[test]
fn a_rotated_rectangle_clip_is_masked() {
    // A square turned 45° about its centre is a diamond: drawn at its
    // centre, not at its corner's place in the box, and through a mask.
    let markup = |transform: &str| {
        svg(
            16,
            16,
            &format!(
                "<clipPath id='c'><rect x='4' y='4' width='8' height='8' transform='{transform}'/>\
                 </clipPath><rect width='16' height='16' fill='black' clip-path='url(#c)'/>"
            ),
        )
    };
    let turned = read(&markup("rotate(45 8 8)"));
    let got = drawn(&turned, 16, 16);
    assert_eq!(px(&got, 8, 8), [0, 0, 0, 255]);
    assert_eq!(px(&got, 4, 4), [0, 0, 0, 0]);
    let bare = least_term(
        &read(&svg(16, 16, "<rect width='16' height='16'/>")),
        16,
        16,
    );
    let square = least_term(&read(&markup("translate(0 0)")), 16, 16);
    assert_eq!(square, bare);
    assert!(least_term(&turned, 16, 16) > bare);
}

#[test]
fn a_clip_is_read_as_a_rectangle_only_when_it_is_one() {
    // A mask costs its bytes: held by what is not a rectangle, not by
    // what is (a rectangle, one drawn as a path from another corner or
    // ending in a move, as exporters write them, eight of one, one
    // holding another).
    let masked = |clip: &str| {
        let markup = svg(
            16,
            16,
            &format!(
                "<clipPath id='c'>{clip}</clipPath>\
                 <rect width='16' height='16' fill='black' clip-path='url(#c)'/>"
            ),
        );
        let bare = least_term(
            &read(&svg(16, 16, "<rect width='16' height='16'/>")),
            16,
            16,
        );
        least_term(&read(&markup), 16, 16) > bare
    };
    let square = "<rect x='2' y='2' width='8' height='8'/>";
    for (clip, mask) in [
        (square.to_string(), false),
        ("<path d='M2 2V10H10V2H2'/>".to_string(), false),
        ("<path d='m 2 2 h 8 v 8 h -8 z m 0 0'/>".to_string(), false),
        (square.repeat(8), false),
        (
            format!("{square}<rect x='3' y='3' width='2' height='2'/>"),
            false,
        ),
        (square.repeat(9), true),
        (
            "<rect x='2' y='2' width='8' height='8' rx='2'/>".to_string(),
            true,
        ),
        ("<path d='M0 0 L8 0 L6 8 L2 8 Z'/>".to_string(), true),
        ("<path d='M2 2H10V10H2Q0 6 2 2Z'/>".to_string(), true),
        (
            "<rect width='6' height='4'/><rect y='4' width='3' height='4'/>".to_string(),
            true,
        ),
    ] {
        assert_eq!(masked(&clip), mask, "{clip}");
    }
    // Two rectangles not holding each other are their union, not its box.
    let got = draw(
        &svg(
            8,
            8,
            "<clipPath id='c'><rect width='6' height='4'/><rect y='4' width='3' height='4'/>\
             </clipPath><rect width='8' height='8' fill='black' clip-path='url(#c)'/>",
        ),
        8,
        8,
    );
    assert_alpha(&got, |x, y| {
        overlap(x, y, (0.0, 0.0, 6.0, 4.0)) + overlap(x, y, (0.0, 4.0, 3.0, 8.0))
    });
}

#[test]
fn a_stroke_through_a_rectangle_clip_is_its_area_within_it() {
    // A butt line from y = 4.25 to 7.75, the clip's top on its edge.
    let got = draw(
        &svg(
            20,
            12,
            "<clipPath id='c'><rect x='3.25' y='4.25' width='10.45' height='5.15'/></clipPath>\
             <path d='M1 6 H30' fill='none' stroke='black' stroke-width='3.5' \
             clip-path='url(#c)'/>",
        ),
        20,
        12,
    );
    assert_alpha(&got, |x, y| overlap(x, y, (3.25, 4.25, 13.7, 7.75)));
}

#[test]
fn a_winding_past_one_through_a_rectangle_clip_is_its_part_inside() {
    // Under a clip whose top cuts row 3 in half: an even-odd frame's
    // hole (winding 2) is empty there, and two rectangles overlapping
    // (winding 2) cover half of it, not all.
    let clipped = |path: &str| {
        draw(
            &svg(
                16,
                8,
                &format!(
                    "<clipPath id='c'><rect x='0' y='3.5' width='16' height='8'/></clipPath>\
                     <path {path} clip-path='url(#c)'/>"
                ),
            ),
            16,
            8,
        )
    };
    let clip = (0.0, 3.5, 16.0, 11.5);
    let within = |x, y, (l, t, r, b): (f64, f64, f64, f64)| {
        overlap(x, y, (l.max(clip.0), t.max(clip.1), r, b.min(clip.3)))
    };
    let hole = clipped("fill-rule='evenodd' d='M1 1H15V7H1Z M4 2H12V6H4Z'");
    assert_alpha(&hole, |x, y| {
        within(x, y, (1.0, 1.0, 15.0, 7.0)) - within(x, y, (4.0, 2.0, 12.0, 6.0))
    });
    let overlapping = clipped("d='M1 1H10V7H1Z M5 1H15V7H5Z'");
    assert_alpha(&overlapping, |x, y| within(x, y, (1.0, 1.0, 15.0, 7.0)));
    // A nested viewport and a symbol's clip their content to fractional
    // edges: an even-odd frame whose hole covers the left of each is
    // drawn right of the hole alone, its cut cells none.
    let frame = "<path fill-rule='evenodd' d='M-3 -3H14V10H-3Z M-2 -2H6V9H-2Z'/>";
    for body in [
        format!("<svg x='2.5' y='1.5' width='11' height='7'>{frame}</svg>"),
        format!(
            "<symbol id='s' viewBox='0 0 11 7'>{frame}</symbol>\
             <use href='#s' x='2.5' y='1.5' width='11' height='7'/>"
        ),
    ] {
        let got = draw(&svg(16, 10, &body), 16, 10);
        assert_alpha(&got, |x, y| overlap(x, y, (8.5, 1.5, 13.5, 8.5)));
    }
}

#[test]
fn a_skewed_rectangle_clip_is_masked() {
    // Skewed by 45° across and down, the clip is a parallelogram, not
    // the box of two of its corners.
    for (transform, (width, height), outside, inside) in [
        ("skewX(45)", (32, 16), (9, 11), (20, 11)),
        ("skewY(45)", (16, 32), (11, 9), (11, 20)),
    ] {
        let got = draw(
            &svg(
                width,
                height,
                &format!(
                    "<clipPath id='c'><rect x='4' y='4' width='8' height='8' \
                     transform='{transform}'/></clipPath>\
                     <rect width='{width}' height='{height}' clip-path='url(#c)'/>"
                ),
            ),
            width as usize,
            height as usize,
        );
        assert_eq!(px(&got, outside.0, outside.1)[3], 0, "{transform}");
        assert_eq!(px(&got, inside.0, inside.1)[3], 255, "{transform}");
    }
}

#[test]
fn a_path_almost_a_rectangle_clips_as_its_shape() {
    // Each would be read as the box from (0, 0) to (8, 8), or (2, 2) to
    // (10, 10), were one of its checks dropped: a side that slants (each
    // of the four, starting across or down), a fifth corner off the
    // first, and a close before the last segment, which ends a subpath.
    // The first pixel named is outside the shape, the second within it
    // and, where the box is the first and third corners', outside that.
    for (d, empty, full) in [
        ("M0 0L8 2V8H0Z", (7, 0), (5, 4)),
        ("M0 0H8L6 8H0Z", (7, 7), (6, 2)),
        ("M0 0H8V8L0 6Z", (0, 7), (5, 4)),
        ("M0 0H8V8H2Z", (0, 7), (5, 4)),
        ("M0 0L2 8H8V0Z", (0, 7), (5, 4)),
        ("M0 0V8L8 6V0Z", (7, 7), (1, 6)),
        ("M0 0V8H8L6 0Z", (7, 0), (5, 4)),
        ("M0 0V8H8V2Z", (7, 0), (5, 4)),
        ("M2 2H10V10H2L5 5", (2, 5), (5, 4)),
        ("M2 2H10ZL10 10H2", (8, 3), (3, 8)),
    ] {
        let got = draw(
            &svg(
                12,
                12,
                &format!(
                    "<clipPath id='c'><path d='{d}'/></clipPath>\
                     <rect width='12' height='12' clip-path='url(#c)'/>"
                ),
            ),
            12,
            12,
        );
        assert_eq!(px(&got, empty.0, empty.1)[3], 0, "{d}");
        assert_eq!(px(&got, full.0, full.1)[3], 255, "{d}");
    }
}

#[test]
fn a_rectangle_drawn_from_any_corner_or_mirrored_is_its_box() {
    // From the top right and the bottom left, and mirrored across: the
    // box from (2, 2) to (10, 10).
    for clip in [
        "<path d='M10 2H2V10H10Z'/>",
        "<path d='M2 10H10V2H2Z'/>",
        "<path d='M2 2H10V10H2Z' transform='translate(12 0) scale(-1 1)'/>",
    ] {
        let markup = svg(
            12,
            12,
            &format!(
                "<clipPath id='c'>{clip}</clipPath>\
                 <rect width='12' height='12' clip-path='url(#c)'/>"
            ),
        );
        assert_alpha(&draw(&markup, 12, 12), |x, y| {
            overlap(x, y, (2.0, 2.0, 10.0, 10.0))
        });
        assert_eq!(
            least_term(&read(&markup), 12, 12),
            least_term(
                &read(&svg(12, 12, "<rect width='12' height='12'/>")),
                12,
                12
            ),
            "{clip}"
        );
    }
}

#[test]
fn rectangles_one_holding_the_rest_are_it_whichever_comes_first() {
    // A rectangle short of each side of the 10 by 10 one after it.
    for short in [
        "x='5' width='5' height='10'",
        "y='5' width='10' height='5'",
        "width='5' height='10'",
        "width='10' height='5'",
    ] {
        let got = draw(
            &svg(
                12,
                12,
                &format!(
                    "<clipPath id='c'><rect {short}/><rect width='10' height='10'/></clipPath>\
                     <rect width='12' height='12' clip-path='url(#c)'/>"
                ),
            ),
            12,
            12,
        );
        assert_alpha(&got, |x, y| overlap(x, y, (0.0, 0.0, 10.0, 10.0)));
    }
}

/// A shape through a group's rectangle clip, 2 to 10 across, and its own
/// masked clip over all 16 by 8.
const MIXED: &str = "<clipPath id='a'><rect x='2' width='8' height='8'/></clipPath>\
     <clipPath id='c'><path d='M0 0H8H16V8H0Z'/></clipPath>\
     <g clip-path='url(#a)'><rect width='16' height='8' clip-path='url(#c)'/></g>";

#[test]
fn a_mixed_span_masks_within_its_rectangle_alone() {
    // The rectangle's use at a clip shape and its segments; the mask
    // over the rectangle's 8 by 8 pixels, one use, so no second; its
    // shape filled there; then the fill within the rectangle.
    let markup = svg(16, 8, MIXED);
    let drawing = read(&markup);
    let shape = first_shape(&drawing);
    let uses = drawing.clip_uses(shape.clip);
    let shapes = |index: usize| {
        let clip = drawing.clip(uses[index].clip).unwrap();
        drawing.clip_shapes(clip.shapes).to_vec()
    };
    let (boxed, masked) = (shapes(0), shapes(1));
    let rect = region(2, 0, 10, 8);
    let mut before = pixels(region(0, 0, 16, 8));
    before += CLIP_SHAPE + drawing.segments(boxed[0].path).len() as u64;
    before += pixels(rect);
    for clip in &masked {
        let own = reach(&drawing, clip, rect);
        let segments = drawing.segments(clip.path).len() as u64;
        before +=
            2 * segments + CLIP_SHAPE + pixels(own) + filled(&drawing, clip.path, false, own).0;
    }
    let mut work = Work::new(DEFAULT_FILL_WORK);
    let mut counted = Counted(0);
    Rasterizer::new()
        .fill_within(
            &UNLIMITED,
            drawing.segments(shape.path).iter().map(td),
            &Affine::IDENTITY,
            td_coverage::coverage::Rule::NonZero,
            rect,
            Some(ClipRect {
                left: 2.0,
                top: 0.0,
                right: 10.0,
                bottom: 8.0,
            }),
            &mut work,
            &mut counted,
        )
        .unwrap();
    let fill = DEFAULT_FILL_WORK - work.left();
    let total = before + fill + counted.0 + 8 * FILL_ROW;
    let least = (before + pixels(rect) + fill).max(total);
    assert_work(&markup, (16, 8), total + OP, least + OP);
    // Its mask holds the rectangle's pixels, and no second use's: what
    // the same through a rectangle for its own clip does not hold.
    let unmasked = svg(16, 8, &MIXED.replace("M0 0H8H16V8H0Z", "M0 0H16V8H0Z"));
    assert_eq!(
        least_term(&drawing, 16, 8) - least_term(&read(&unmasked), 16, 8),
        64
    );
    let got = drawn(&drawing, 16, 8);
    for x in 0..16 {
        assert_eq!(
            px(&got, x, 4)[3],
            if (2..10).contains(&x) { 255 } else { 0 }
        );
    }
}

#[test]
fn a_clip_in_the_bounding_box_is_of_the_box() {
    let got = draw(
        &svg(
            32,
            32,
            "<clipPath id='c' clipPathUnits='objectBoundingBox'>\
             <rect x='0.25' y='0.5' width='0.5' height='0.25'/></clipPath>\
             <rect x='8' y='4' width='16' height='24' fill='black' clip-path='url(#c)'/>",
        ),
        32,
        32,
    );
    assert_alpha(&got, |x, y| overlap(x, y, (12.0, 16.0, 20.0, 22.0)));
}

#[test]
fn clips_nested_intersect_and_a_clip_rule_makes_its_holes() {
    // A group's clip and its shape's own intersect; the inner clip is a
    // ring by even-odd.
    let got = draw(
        &svg(
            32,
            32,
            "<clipPath id='a'><rect x='4.5' y='4' width='15.25' height='24'/></clipPath>\
             <clipPath id='b'><path clip-rule='evenodd' \
             d='M2 6.5 H32 V32 H2 Z M12.5 12 H16 V16.25 H12.5 Z'/></clipPath>\
             <g clip-path='url(#a)'><rect width='32' height='32' fill='black' clip-path='url(#b)'/></g>",
        ),
        32,
        32,
    );
    // The edges cross at right angles, partly within a pixel (column 4
    // of a, row 6 of b): there the product is the area, a quarter, and
    // the lesser of the two a half.
    assert_alpha(&got, |x, y| {
        let a = overlap(x, y, (4.5, 4.0, 19.75, 28.0));
        let b = overlap(x, y, (2.0, 6.5, 32.0, 32.0)) - overlap(x, y, (12.5, 12.0, 16.0, 16.25));
        a * b
    });
    assert_eq!(px(&got, 4, 6)[3], 64);
}

#[test]
fn a_clips_transform_maps_its_box_into_the_user_space() {
    // CSS Masking 1 §6.1: objectBoundingBox is the contents' coordinate
    // system, the box's; the clipPath's `transform` maps that into the
    // referencing element's user space. So a quarter of a user unit
    // across, not a quarter of the box.
    let got = draw(
        &svg(
            40,
            20,
            "<clipPath id='c' clipPathUnits='objectBoundingBox' transform='translate(0.25 0)'>\
             <rect width='0.5' height='1'/></clipPath>\
             <rect x='4' y='2' width='32' height='16' fill='black' clip-path='url(#c)'/>",
        ),
        40,
        20,
    );
    assert_alpha(&got, |x, y| overlap(x, y, (4.25, 2.0, 20.25, 18.0)));
}

#[test]
fn a_clip_is_mapped_by_its_users_its_own_and_its_shapes_transforms() {
    // The space of the element that names it (a group's translation),
    // the clipPath's transform, and each clip shape's own.
    let got = draw(
        &svg(
            32,
            16,
            "<clipPath id='c' transform='translate(2.5 0)'>\
             <rect transform='translate(0 1.5)' width='6' height='4'/></clipPath>\
             <g transform='translate(3 1)'><rect width='20' height='12' fill='black' \
             clip-path='url(#c)'/></g>",
        ),
        32,
        16,
    );
    assert_alpha(&got, |x, y| overlap(x, y, (5.5, 2.5, 11.5, 6.5)));
}

#[test]
fn a_clip_past_td_uis_bounds_clips_everything_and_the_rest_is_drawn() {
    // A group, the clipPath and its rectangle each scaled by 10⁹ (td-svg
    // holds each to 5·10⁸), and the rectangle 10⁹ wide: its points are
    // 6·10³⁴ from the origin, past the 2¹⁰⁰ td-coverage fills. That use clips
    // everything, where it would have refused the picture; the shape it
    // clips (half a pixel at the origin) is not drawn, and the rectangle
    // beside it is.
    let drawing = read(&svg(
        16,
        16,
        "<clipPath id='c' transform='scale(1e9)'><rect transform='scale(1e9)' width='1e9' \
         height='1e9'/></clipPath>\
         <g transform='scale(1e9)'><rect width='1e-9' height='1e-9' fill='red' \
         clip-path='url(#c)'/></g>\
         <rect x='8' y='8' width='4' height='4' fill='black'/>",
    ));
    let got = drawn(&drawing, 16, 16);
    assert_eq!(px(&got, 9, 9), [0, 0, 0, 255]);
    assert_eq!(px(&got, 0, 0), [0, 0, 0, 0]);
}

#[test]
fn an_empty_clip_clips_everything() {
    let got = draw(
        &svg(
            8,
            8,
            "<clipPath id='c'></clipPath><rect width='8' height='8' fill='black' clip-path='url(#c)'/>",
        ),
        8,
        8,
    );
    assert!(got.bgra.iter().all(|&b| b == 0));
}

#[test]
fn clip_shapes_meeting_at_an_edge_cover_it_whole() {
    // Two rectangles of one clip meet half way across column 5: each
    // covers half of it, and their union all of it, with no seam.
    let got = draw(
        &svg(
            12,
            4,
            "<clipPath id='c'><rect x='1' y='0' width='4.5' height='4'/>\
             <rect x='5.5' y='0' width='5.5' height='4'/></clipPath>\
             <rect width='12' height='4' fill='black' clip-path='url(#c)'/>",
        ),
        12,
        4,
    );
    for y in 0..4 {
        assert_eq!(px(&got, 5, y), [0, 0, 0, 255], "{y}");
        assert_eq!(px(&got, 0, y)[3], 0);
        assert_eq!(px(&got, 11, y)[3], 0);
    }
}

#[test]
fn shapes_after_one_another_are_drawn_through_their_own_clips() {
    // The second shape's clip is another than the first's: a mask kept
    // for the first must not draw it.
    let got = draw(
        &svg(
            16,
            8,
            "<clipPath id='l'><rect width='8' height='8'/></clipPath>\
             <clipPath id='r'><rect x='8' width='8' height='8'/></clipPath>\
             <rect width='16' height='8' fill='red' clip-path='url(#l)'/>\
             <rect width='16' height='8' fill='blue' clip-path='url(#r)'/>",
        ),
        16,
        8,
    );
    assert_eq!(px(&got, 2, 4), [0, 0, 255, 255]);
    assert_eq!(px(&got, 12, 4), [255, 0, 0, 255]);
}

/// The work a drawing spends.
fn spent(markup: &str, width: usize, height: usize) -> u64 {
    let term = Budget::new(256 << 20).unwrap();
    let mut work = WORK;
    paint(
        &read(markup),
        width,
        height,
        &term,
        &mut work,
        &AtomicBool::new(false),
    )
    .unwrap();
    WORK - work
}

#[test]
fn a_mask_is_made_once_for_shapes_sharing_its_clips() {
    // A second shape through the same clip costs what a second shape
    // with no clip does: its mask is the first's.
    let clip = "<clipPath id='c'><path d='M0 0H8H16V16H0Z'/></clipPath>";
    let shape =
        |clip: &str| format!("<rect x='2' y='2' width='9' height='9' fill='black' {clip}/>");
    let clipped = shape("clip-path='url(#c)'");
    let plain = shape("");
    let one = spent(&svg(16, 16, &format!("{clip}{clipped}")), 16, 16);
    let two = spent(&svg(16, 16, &format!("{clip}{clipped}{clipped}")), 16, 16);
    let one_plain = spent(&svg(16, 16, &plain), 16, 16);
    let two_plain = spent(&svg(16, 16, &format!("{plain}{plain}")), 16, 16);
    assert_eq!(two - one, two_plain - one_plain);
    // A rectangle's clip, kept too: the second shape costs the first's
    // fill within it, over the pixels it reaches, not its own region's.
    let clip = "<clipPath id='c'><rect width='8.5' height='16'/></clipPath>";
    let alone = spent(&svg(16, 16, ""), 16, 16);
    let one = spent(&svg(16, 16, &format!("{clip}{clipped}")), 16, 16);
    let two = spent(&svg(16, 16, &format!("{clip}{clipped}{clipped}")), 16, 16);
    assert_eq!(two - one, one - alone - (CLIP_SHAPE + 5));
}

// ------------------------------------------------------------- layers

#[test]
fn a_group_opacity_is_its_layers_not_each_shapes() {
    // Two opaque squares overlapping in a group at half opacity: the
    // overlap is the top square at half, not the two halves over each
    // other (alpha 191).
    let got = draw(
        &svg(
            12,
            12,
            "<g opacity='0.5'><rect width='8' height='8' fill='red'/>\
             <rect x='4' y='4' width='8' height='8' fill='blue'/></g>",
        ),
        12,
        12,
    );
    assert_eq!(px(&got, 6, 6), [128, 0, 0, 128]);
    assert_eq!(px(&got, 1, 1), [0, 0, 128, 128]);
    assert_eq!(px(&got, 10, 10), [128, 0, 0, 128]);
    // Nested, at a half and a half: a quarter.
    let got = draw(
        &svg(
            4,
            4,
            "<g opacity='0.5'><rect width='4' height='4' fill='white'/>\
             <g opacity='0.5'><rect width='2' height='2' fill='black'/>\
             <rect x='1' y='1' width='2' height='2' fill='black'/></g></g>",
        ),
        4,
        4,
    );
    // The inner layer black, at half over the outer's white: grey, at
    // half. Folded, each black square at a half over the white, it would
    // be a quarter of white at half: 32.
    assert_eq!(px(&got, 1, 1), [64, 64, 64, 128]);
}

#[test]
fn a_shape_at_partial_cover_and_opacity_rounds_once() {
    // Half of column 0, opaque red: alpha 128. Red at 0.4 over white:
    // each channel 255 × 0.6 + 255 × 0.4, red 255, the others 153.
    let got = draw(
        &svg(
            4,
            1,
            "<rect x='0.5' width='1.5' height='1' fill='red'/>\
             <rect x='2' width='2' height='1' fill='white'/>\
             <rect x='2' width='2' height='1' fill='red' fill-opacity='0.4'/>",
        ),
        4,
        1,
    );
    assert_eq!(px(&got, 0, 0), [0, 0, 128, 128]);
    assert_eq!(px(&got, 1, 0), [0, 0, 255, 255]);
    assert_eq!(px(&got, 2, 0), [153, 153, 255, 255]);
    // A quarter of a pixel covered (64), half of it within a masked clip
    // (128), at 0.702 (179): 64 × 128 × 179 / 255² is 22.5 + 0.004, 23.
    // The cover and the mask rounded first, it is 22.
    let got = draw(
        &svg(
            1,
            1,
            "<clipPath id='c'><path d='M0 0.5H0.5H1V1H0Z'/></clipPath>\
             <rect x='0.75' width='0.25' height='1' fill='black' fill-opacity='0.702' \
             clip-path='url(#c)'/>",
        ),
        1,
        1,
    );
    assert_eq!(px(&got, 0, 0), [0, 0, 0, 23]);
    // A run td-coverage reports solid at half cover (a row half covered, past
    // its last edge to the picture's) at 0.702: 128 × 179 / 255 is
    // 89.85, 90.
    let got = draw(
        &svg(
            64,
            2,
            "<rect x='0.5' y='0.5' width='100' height='1' fill='black' fill-opacity='0.702'/>",
        ),
        64,
        2,
    );
    assert_eq!(px(&got, 30, 0), [0, 0, 0, 90]);
}

// ---------------------------------------------------------- strokes

/// What a canvas gathers from a fill or stroke, by row.
struct Cover {
    width: usize,
    alpha: Vec<u8>,
}

impl Spans for Cover {
    fn span(&mut self, y: i32, x: i32, alpha: &[u8]) {
        for (i, &a) in alpha.iter().enumerate() {
            self.alpha[y as usize * self.width + x as usize + i] = a;
        }
    }
    fn solid(&mut self, y: i32, x: i32, len: u32, alpha: u8) {
        for i in 0..len as usize {
            self.alpha[y as usize * self.width + x as usize + i] = alpha;
        }
    }
}

#[test]
fn a_stroke_is_td_uis_under_the_fitted_map() {
    // A dashed, round-joined stroke under a viewBox of half the size: the
    // painter's alpha is td-coverage's coverage of the same stroke under the
    // map the viewBox fits.
    let drawing = read(
        "<svg xmlns='http://www.w3.org/2000/svg' width='32' height='32' viewBox='0 0 16 16'>\
         <path d='M2 3 L13 4 Q 14 12 4 13' fill='none' stroke='black' stroke-width='1.5' \
         stroke-linejoin='round' stroke-linecap='square' stroke-dasharray='4 1.5'/></svg>",
    );
    let got = drawn(&drawing, 32, 32);
    let map = Affine {
        a: 2.0,
        b: 0.0,
        c: 0.0,
        d: 2.0,
        e: 0.0,
        f: 0.0,
    };
    let mut cover = Cover {
        width: 32,
        alpha: vec![0; 32 * 32],
    };
    let path = [
        td_coverage::coverage::Segment::Move((2.0, 3.0)),
        td_coverage::coverage::Segment::Line((13.0, 4.0)),
        td_coverage::coverage::Segment::Quad((14.0, 12.0), (4.0, 13.0)),
    ];
    let stroke = td_coverage::stroke::Stroke {
        width: 1.5,
        join: td_coverage::stroke::Join::Round,
        cap: td_coverage::stroke::Cap::Square,
        miter_limit: 4.0,
        dashes: &[4.0, 1.5],
        dash_offset: 0.0,
    };
    let mut work = Work::new(DEFAULT_FILL_WORK);
    Rasterizer::new()
        .stroke(
            &UNLIMITED,
            path,
            &map,
            &stroke,
            Region {
                left: 0,
                top: 0,
                right: 32,
                bottom: 32,
            },
            &mut work,
            &mut cover,
        )
        .unwrap();
    for y in 0..32 {
        for x in 0..32 {
            assert_eq!(px(&got, x, y)[3], cover.alpha[y * 32 + x], "({x},{y})");
        }
    }
}

#[test]
fn a_strokes_opacity_dashes_and_miters_are_td_uis_under_its_map() {
    // A sharp miter (6.1 times the half width, within a limit of 10) at
    // the top of a dashed path offset into its pattern, at half opacity,
    // under a fit of 2 and the shape's own translation. The painter's
    // alpha is td-coverage's coverage of that stroke times the opacity's level,
    // 128, rounded once.
    let drawing = read(
        "<svg xmlns='http://www.w3.org/2000/svg' width='32' height='32' viewBox='0 0 16 16'>\
         <path transform='translate(0 4)' d='M6 15 L8 3 L10 15' fill='none' stroke='black' \
         stroke-width='1.5' stroke-miterlimit='10' stroke-dasharray='9 1.5' \
         stroke-dashoffset='1.25' stroke-opacity='0.5'/></svg>",
    );
    let got = drawn(&drawing, 32, 32);
    let map = Affine {
        a: 2.0,
        b: 0.0,
        c: 0.0,
        d: 2.0,
        e: 0.0,
        f: 8.0,
    };
    let mut cover = Cover {
        width: 32,
        alpha: vec![0; 32 * 32],
    };
    let pen = td_coverage::stroke::Stroke {
        width: 1.5,
        join: td_coverage::stroke::Join::Miter,
        cap: td_coverage::stroke::Cap::Butt,
        miter_limit: 10.0,
        dashes: &[9.0, 1.5],
        dash_offset: 1.25,
    };
    let mut work = Work::new(DEFAULT_FILL_WORK);
    Rasterizer::new()
        .stroke(
            &UNLIMITED,
            drawing.segments(first_shape(&drawing).path).iter().map(td),
            &map,
            &pen,
            region(0, 0, 32, 32),
            &mut work,
            &mut cover,
        )
        .unwrap();
    // The miter's tip, above where the bounds and √2 of the half width
    // reach.
    assert!(cover.alpha[5 * 32 + 16] > 0);
    for y in 0..32 {
        for x in 0..32 {
            let c = u32::from(cover.alpha[y * 32 + x]);
            let want = ((c * 255 * 128 + 32_512) / 65_025) as u8;
            assert_eq!(px(&got, x, y)[3], want, "({x},{y})");
        }
    }
}

#[test]
fn a_strokes_gradient_is_in_the_shapes_user_space() {
    // Black to white from user x 0 to 16, the shape moved 8 across: at
    // device x the gradient is at x - 8.
    let got = draw(
        &svg(
            32,
            8,
            &format!(
                "<linearGradient id='g' gradientUnits='userSpaceOnUse' x1='0' y1='0' x2='16' \
                 y2='0'>{BLACK_WHITE}</linearGradient>\
                 <path transform='translate(8 0)' d='M0 4 H16' fill='none' stroke='url(#g)' \
                 stroke-width='8'/>"
            ),
        ),
        32,
        8,
    );
    for x in 8..24 {
        let want = premultiplied(grey((x as f64 + 0.5 - 8.0) / 16.0));
        let g = px(&got, x, 4);
        assert!(g[0].abs_diff(want[0]) <= 1, "{x}: {g:?} {want:?}");
    }
}

#[test]
fn a_mask_kept_for_one_target_is_not_another_targets() {
    // A group's clip is one span for all it holds: a shape in its nested
    // layer makes the mask over that layer's few pixels, and the shape
    // after it, in the outer layer, needs one over more.
    let got = draw(
        &svg(
            16,
            8,
            "<clipPath id='c'><path d='M0 0H8H16V8H0Z'/></clipPath>\
             <g opacity='0.5' clip-path='url(#c)'><g opacity='0.5'><rect width='3' height='3'/></g>\
             <rect x='8' width='4' height='4'/></g>",
        ),
        16,
        8,
    );
    assert_eq!(px(&got, 9, 1), [0, 0, 0, 128]);
}

#[test]
fn a_clips_rectangle_reaches_its_control_points() {
    // A curve bulging to y = 4 between ends at y = 12: the mask's
    // rectangle is where its control point reaches, not only its ends.
    let got = draw(
        &svg(
            16,
            16,
            "<clipPath id='c'><path d='M2 12 Q 8 -4 14 12 Z'/></clipPath>\
             <rect width='16' height='16' fill='black' clip-path='url(#c)'/>",
        ),
        16,
        16,
    );
    assert_eq!(px(&got, 8, 6), [0, 0, 0, 255]);
    // A cubic's two control points, bulging to y = 0.
    let got = draw(
        &svg(
            16,
            16,
            "<clipPath id='c'><path d='M2 12 C 2 -4 14 -4 14 12 Z'/></clipPath>\
             <rect width='16' height='16' fill='black' clip-path='url(#c)'/>",
        ),
        16,
        16,
    );
    assert_eq!(px(&got, 8, 3), [0, 0, 0, 255]);
}

#[test]
fn a_clips_transforms_apply_user_then_clip_then_shape() {
    // The clipPath's scale between the user's translation and the
    // shape's own: the rectangle at 0 to 3 by 1.5 to 3.5 is doubled, then
    // moved by (3, 1), to 3 to 9 by 4 to 8.
    let got = draw(
        &svg(
            32,
            16,
            "<clipPath id='c' transform='scale(2)'>\
             <rect transform='translate(0 1.5)' width='3' height='2'/></clipPath>\
             <g transform='translate(3 1)'><rect width='20' height='12' fill='black' \
             clip-path='url(#c)'/></g>",
        ),
        32,
        16,
    );
    assert_alpha(&got, |x, y| overlap(x, y, (3.0, 4.0, 9.0, 8.0)));
}

#[test]
fn a_use_past_td_uis_bounds_clips_everything_its_other_shapes_cover() {
    // The group's and the clip's scales held to 5·10⁸ each: the first
    // clip shape is 10 pixels, the second's points past td-coverage's bounds.
    // Without the second the first's 10 pixels are drawn; with it,
    // nothing.
    let markup = |second: &str| {
        svg(
            16,
            16,
            &format!(
                "<clipPath id='c' transform='scale(1e9)'><rect width='4e-17' height='4e-17'/>\
                 {second}</clipPath><g transform='scale(1e9)'><rect width='3.2e-8' \
                 height='3.2e-8' fill='black' clip-path='url(#c)'/></g>"
            ),
        )
    };
    let alone = draw(&markup(""), 16, 16);
    assert_eq!(px(&alone, 5, 5), [0, 0, 0, 255]);
    let past = draw(
        &markup("<rect transform='scale(1e9)' width='1e9' height='1e9'/>"),
        16,
        16,
    );
    assert!(past.bgra.iter().all(|&b| b == 0));
}

#[test]
fn a_solid_run_is_drawn_whole_in_a_layer_off_the_device() {
    // A rectangle past the picture's right, in a layer from row 4: td-coverage
    // reports most of each row as one solid run. Its rows, every pixel:
    // the layer's half of black from column 2 to the edge.
    let open = "<linearGradient id='g'><stop offset='0'/><stop offset='1'/></linearGradient>";
    let plain = draw(
        &svg(
            16,
            16,
            "<g opacity='0.5'><rect x='2' y='5' width='40' height='3'/></g>",
        ),
        16,
        16,
    );
    for y in 0..16 {
        for x in 0..16 {
            let want = if (5..8).contains(&y) && x >= 2 {
                [0, 0, 0, 128]
            } else {
                [0; 4]
            };
            assert_eq!(px(&plain, x, y), want, "{x}, {y}");
        }
    }
    // Through a mask from row 5 and column 3, half covering columns 4 and
    // 10 (a rectangle drawn with a fifth corner, so not read as one):
    // each cell as a gradient's of the same black makes it, cell by cell,
    // and only within the mask.
    let masked = |fill: &str| {
        draw(
            &svg(
                16,
                16,
                &format!(
                    "{open}<clipPath id='c'><path d='M4.5 6H7.5H10.5V22H4.5Z'/>\
                     </clipPath><g opacity='0.5'><rect x='2' y='5' width='40' height='3' \
                     fill='{fill}' clip-path='url(#c)'/></g>"
                ),
            ),
            16,
            16,
        )
    };
    let solid = masked("black");
    assert_eq!(solid.bgra, masked("url(#g)").bgra);
    for y in 0..16 {
        for x in 0..16 {
            let alpha = px(&solid, x, y)[3];
            let want = match (y, x) {
                (6 | 7, 5..10) => 128,
                (6 | 7, 4 | 10) => 64,
                _ => 0,
            };
            assert_eq!(alpha, want, "{x}, {y}");
        }
    }
}

// ------------------------------------------------- work, memory, bounds

const SMALL: &str = "<svg xmlns='http://www.w3.org/2000/svg' width='8' height='8'>\
                     <rect x='1' y='1' width='4' height='4' fill='black'/></svg>";

/// What td-coverage charges one fill or stroke, and the cells it reports.
struct Counted(u64);

impl Spans for Counted {
    fn span(&mut self, _: i32, _: i32, alpha: &[u8]) {
        self.0 += alpha.len() as u64;
    }
    fn solid(&mut self, _: i32, _: i32, len: u32, _: u8) {
        self.0 += u64::from(len);
    }
}

fn td(segment: &td_svg::Segment) -> td_coverage::coverage::Segment {
    use td_coverage::coverage::Segment as S;
    match *segment {
        td_svg::Segment::Move(p) => S::Move(p),
        td_svg::Segment::Line(p) => S::Line(p),
        td_svg::Segment::Quad(c, p) => S::Quad(c, p),
        td_svg::Segment::Cubic(c1, c2, p) => S::Cubic(c1, c2, p),
        td_svg::Segment::Close => S::Close,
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

/// td-coverage's (work, cells reported) filling `span` under the identity.
fn filled(drawing: &Drawing, span: td_svg::Span, evenodd: bool, within: Region) -> (u64, u64) {
    let mut work = Work::new(DEFAULT_FILL_WORK);
    let mut counted = Counted(0);
    let rule = if evenodd {
        td_coverage::coverage::Rule::EvenOdd
    } else {
        td_coverage::coverage::Rule::NonZero
    };
    Rasterizer::new()
        .fill(
            &UNLIMITED,
            drawing.segments(span).iter().map(td),
            &Affine::IDENTITY,
            rule,
            within,
            &mut work,
            &mut counted,
        )
        .unwrap();
    (DEFAULT_FILL_WORK - work.left(), counted.0)
}

/// The first shape of a drawing.
fn first_shape(drawing: &Drawing) -> Shape {
    drawing
        .ops()
        .iter()
        .find_map(|op| match op {
            Op::Shape(shape) => Some(*shape),
            _ => None,
        })
        .unwrap()
}

/// `markup` at `size` spends exactly `total`, paints with `least` work and
/// is refused `Error::Work` a unit short of it.
fn assert_work(markup: &str, (width, height): (usize, usize), total: u64, least: u64) {
    let drawing = read(markup);
    let term = Budget::new(64 << 20).unwrap();
    let mut work = WORK;
    paint(
        &drawing,
        width,
        height,
        &term,
        &mut work,
        &AtomicBool::new(false),
    )
    .unwrap();
    assert_eq!(WORK - work, total, "spent\n{markup}");
    let mut work = least;
    let painted = paint(
        &drawing,
        width,
        height,
        &term,
        &mut work,
        &AtomicBool::new(false),
    );
    assert!(painted.is_ok(), "{markup}");
    drop(painted);
    assert_eq!(work, least - total);
    let mut work = least - 1;
    assert_eq!(
        paint(
            &drawing,
            width,
            height,
            &term,
            &mut work,
            &AtomicBool::new(false)
        )
        .err(),
        Some(Error::Work),
        "{markup}"
    );
    assert_eq!(term.used(), Budget::metadata_bytes());
}

#[test]
fn a_drawing_spends_its_work_exactly_and_is_refused_a_unit_short() {
    // 64 pixels cleared; the op's work; its region (the rectangle's
    // pixels and one about, 6 by 6) charged a unit a cell before td-coverage
    // fills it, all but the cells td-coverage reported and a unit a row given
    // back; and what td-coverage charged the fill. The most it holds at once
    // is the whole region's charge.
    let drawing = read(SMALL);
    let (fill, cells) = filled(
        &drawing,
        first_shape(&drawing).path,
        false,
        region(0, 0, 6, 6),
    );
    let rows = 6 * FILL_ROW;
    assert_work(
        SMALL,
        (8, 8),
        64 + OP + fill + cells + rows,
        64 + OP + 36 + fill,
    );
    // A gradient's cell costs 24.
    let gradient = "<svg xmlns='http://www.w3.org/2000/svg' width='8' height='8'>\
                    <linearGradient id='g'><stop offset='0'/><stop offset='1' stop-color='red'/>\
                    </linearGradient><rect x='1' y='1' width='4' height='4' fill='url(#g)'/></svg>";
    assert_work(
        gradient,
        (8, 8),
        64 + OP + fill + 24 * cells + rows,
        64 + OP + 24 * 36 + fill,
    );
    // A layer over the group's 6 by 6 pixels, 2 a pixel, as it is pushed;
    // an op's work for its push and its pop.
    let layered = "<svg xmlns='http://www.w3.org/2000/svg' width='8' height='8'>\
                   <g opacity='0.5'><rect x='1' y='1' width='4' height='4'/></g></svg>";
    // The most it holds is the shape's region charge, or, the pop's
    // charge coming after the shape gives back its cells, the whole.
    let total = 64 + OP + 72 + OP + fill + cells + rows + OP;
    assert_work(
        layered,
        (8, 8),
        total,
        (64 + OP + 72 + OP + 36 + fill).max(total),
    );
    // An op whose opacity is no level at all costs its op's work, and
    // draws nothing.
    let faint = "<svg xmlns='http://www.w3.org/2000/svg' width='8' height='8'>\
                 <rect x='1' y='1' width='4' height='4' fill-opacity='0.0019'/></svg>";
    assert_work(faint, (8, 8), 64 + OP, 64 + OP);
    assert!(draw(faint, 8, 8).bgra.iter().all(|&b| b == 0));
    // So does a stroke of no level, and a fill or a stroke whose own
    // opacity is whole but whose shape's is no level.
    for faint in [
        "<path d='M1 4 H7' fill='none' stroke='black' stroke-opacity='0.0019'/>",
        "<rect x='1' y='1' width='4' height='4' opacity='0.0019'/>",
        "<path d='M1 4 H7' fill='none' stroke='black' opacity='0.0019'/>",
    ] {
        let faint = svg(8, 8, faint);
        assert_work(&faint, (8, 8), 64 + OP, 64 + OP);
    }
}

#[test]
fn a_strokes_shape_opacity_is_its_own() {
    // Folded into a shape that only strokes: half a level, not whole.
    let got = draw(
        &svg(
            16,
            8,
            "<path d='M0 4 H16' fill='none' stroke='black' stroke-width='4' opacity='0.5'/>",
        ),
        16,
        8,
    );
    assert_eq!(px(&got, 8, 4), [0, 0, 0, 128]);
}

#[test]
fn a_stroke_spends_what_td_ui_charges_and_its_cells() {
    // Its region the path's bounds grown by half its width times the
    // miter limit, 4 each way: the whole picture.
    let markup = "<svg xmlns='http://www.w3.org/2000/svg' width='8' height='8'>\
                  <path d='M1 4 H7' fill='none' stroke='black' stroke-width='2'/></svg>";
    let drawing = read(markup);
    let shape = first_shape(&drawing);
    let mut work = Work::new(DEFAULT_FILL_WORK);
    let mut counted = Counted(0);
    let pen = td_coverage::stroke::Stroke {
        width: 2.0,
        join: td_coverage::stroke::Join::Miter,
        cap: td_coverage::stroke::Cap::Butt,
        miter_limit: 4.0,
        dashes: &[],
        dash_offset: 0.0,
    };
    Rasterizer::new()
        .stroke(
            &UNLIMITED,
            drawing.segments(shape.path).iter().map(td),
            &Affine::IDENTITY,
            &pen,
            region(0, 0, 8, 8),
            &mut work,
            &mut counted,
        )
        .unwrap();
    let stroke = DEFAULT_FILL_WORK - work.left();
    let rows = 8 * STROKE_ROW;
    let total = 64 + OP + stroke + counted.0 + rows;
    assert_work(markup, (8, 8), total, (64 + OP + 64 + stroke).max(total));
    // A gradient's: 24 a cell.
    let gradient = svg(
        8,
        8,
        "<linearGradient id='g' gradientUnits='userSpaceOnUse' x2='8'><stop offset='0'/>\
         <stop offset='1' stop-color='red'/></linearGradient>\
         <path d='M1 4 H7' fill='none' stroke='url(#g)' stroke-width='2'/>",
    );
    let total = 64 + OP + stroke + 24 * counted.0 + rows;
    assert_work(
        &gradient,
        (8, 8),
        total,
        (64 + OP + 24 * 64 + stroke).max(total),
    );
}

/// The pixels a clip shape's points reach, a pixel more each way,
/// within `within`, under the identity.
fn reach(drawing: &Drawing, shape: &ClipShape, within: Region) -> Region {
    let (mut lo, mut hi) = (
        (f32::INFINITY, f32::INFINITY),
        (f32::NEG_INFINITY, f32::NEG_INFINITY),
    );
    for segment in drawing.segments(shape.path) {
        let points: Vec<(f32, f32)> = match *segment {
            td_svg::Segment::Move(p) | td_svg::Segment::Line(p) => vec![p],
            td_svg::Segment::Quad(c, p) => vec![c, p],
            td_svg::Segment::Cubic(c1, c2, p) => vec![c1, c2, p],
            td_svg::Segment::Close => vec![],
        };
        for (x, y) in points {
            lo = (lo.0.min(x), lo.1.min(y));
            hi = (hi.0.max(x), hi.1.max(y));
        }
    }
    let clamp = |v: f32, a: i32, b: i32| (v as i32).clamp(a, b);
    let left = clamp(lo.0.floor() - 1.0, within.left, within.right);
    let top = clamp(lo.1.floor() - 1.0, within.top, within.bottom);
    let right = clamp(hi.0.ceil() + 1.0, within.left, within.right).max(left);
    let bottom = clamp(hi.1.ceil() + 1.0, within.top, within.bottom).max(top);
    region(left, top, right, bottom)
}

fn pixels(r: Region) -> u64 {
    ((r.right - r.left) * (r.bottom - r.top)) as u64
}

fn meet(a: Region, b: Region) -> Region {
    let (left, top) = (a.left.max(b.left), a.top.max(b.top));
    region(
        left,
        top,
        a.right.min(b.right).max(left),
        a.bottom.min(b.bottom).max(top),
    )
}

fn hull(a: Region, b: Region) -> Region {
    region(
        a.left.min(b.left),
        a.top.min(b.top),
        a.right.max(b.right),
        a.bottom.max(b.bottom),
    )
}

/// The work of the mask of the drawing's first shape's clip uses over
/// `target` and of the fill of that shape through it, regions under the
/// identity: each clip shape's segments read twice (for the mask's
/// rectangle, where all uses reach, and its own); the mask cleared, and
/// with more than one use a second use's coverage too, and from the
/// third on each use's again; each shape's region charged and filled;
/// each use past the first multiplied in; then the shape as a fill over
/// its region within the mask. (total, least)
fn clipped_work(drawing: &Drawing, target: Region, shape_region: Region) -> (u64, u64) {
    let shape = first_shape(drawing);
    let uses: Vec<Vec<ClipShape>> = drawing
        .clip_uses(shape.clip)
        .iter()
        .map(|u| {
            let clip = drawing.clip(u.clip).unwrap();
            drawing.clip_shapes(clip.shapes).to_vec()
        })
        .collect();
    let rect = uses.iter().fold(target, |rect, shapes| {
        let reached = shapes
            .iter()
            .map(|s| reach(drawing, s, target))
            .reduce(hull)
            .unwrap();
        meet(rect, reached)
    });
    let n = uses.len() as u64;
    let area = pixels(rect);
    let mut mask = area * (1 + u64::from(n > 1) + n.saturating_sub(2) + (n - 1));
    for clip in uses.iter().flatten() {
        let own = reach(drawing, clip, rect);
        let evenodd = clip.rule == td_svg::FillRule::EvenOdd;
        let segments = drawing.segments(clip.path).len() as u64;
        mask +=
            2 * segments + CLIP_SHAPE + pixels(own) + filled(drawing, clip.path, evenodd, own).0;
    }
    let within = meet(shape_region, rect);
    let (fill, cells) = filled(drawing, shape.path, false, within);
    let before = pixels(target) + mask;
    let total = before + fill + cells + (within.bottom - within.top) as u64 * FILL_ROW;
    (total, (before + pixels(within) + fill).max(total))
}

/// The work of the drawing's first shape through clip uses that are all
/// rectangles meeting in `clip`, over `target`: each use's shapes at a
/// clip shape's work and their segments, no mask, then the shape as a
/// fill within the rectangle over its region within the rectangle's
/// pixels. (total, least)
fn boxed_work(
    drawing: &Drawing,
    target: Region,
    shape_region: Region,
    clip: ClipRect,
) -> (u64, u64) {
    let shape = first_shape(drawing);
    let mut uses = 0;
    for clip_use in drawing.clip_uses(shape.clip) {
        let clip = drawing.clip(clip_use.clip).unwrap();
        for clip_shape in drawing.clip_shapes(clip.shapes) {
            uses += CLIP_SHAPE + drawing.segments(clip_shape.path).len() as u64;
        }
    }
    let reach = region(
        clip.left.floor() as i32,
        clip.top.floor() as i32,
        clip.right.ceil() as i32,
        clip.bottom.ceil() as i32,
    );
    let within = meet(meet(shape_region, reach), target);
    let mut work = Work::new(DEFAULT_FILL_WORK);
    let mut counted = Counted(0);
    Rasterizer::new()
        .fill_within(
            &UNLIMITED,
            drawing.segments(shape.path).iter().map(td),
            &Affine::IDENTITY,
            td_coverage::coverage::Rule::NonZero,
            within,
            Some(clip),
            &mut work,
            &mut counted,
        )
        .unwrap();
    let fill = DEFAULT_FILL_WORK - work.left();
    let before = pixels(target) + uses;
    let total = before + fill + counted.0 + (within.bottom - within.top) as u64 * FILL_ROW;
    (total, (before + pixels(within) + fill).max(total))
}

#[test]
fn a_rectangle_clipped_fill_spends_its_shapes_and_no_mask() {
    // One use of one rectangle: its shape and five segments, and a fill
    // within it over its 3 by 3 pixels.
    let one = svg(
        8,
        8,
        "<clipPath id='c'><rect x='2.5' y='2' width='2.25' height='3'/></clipPath>\
         <rect width='8' height='8' clip-path='url(#c)'/>",
    );
    let clip = ClipRect {
        left: 2.5,
        top: 2.0,
        right: 4.75,
        bottom: 5.0,
    };
    let (total, least) = boxed_work(&read(&one), region(0, 0, 8, 8), region(0, 0, 8, 8), clip);
    assert_work(&one, (8, 8), total + OP, least + OP);
    // Two uses and three, meeting in 4 to 12.
    let clip = ClipRect {
        left: 4.0,
        top: 0.0,
        right: 12.0,
        bottom: 8.0,
    };
    for markup in [NESTED_TWO, NESTED_THREE] {
        let markup = svg(16, 8, markup);
        let drawing = read(&markup);
        let (total, least) = boxed_work(&drawing, region(0, 0, 16, 8), region(0, 0, 16, 8), clip);
        assert_work(&markup, (16, 8), total + OP, least + OP);
    }
}

#[test]
fn a_clipped_fill_spends_its_masks_work_exactly() {
    // A rectangle's clip, one shape, masked (it has five corners).
    let one = "<svg xmlns='http://www.w3.org/2000/svg' width='8' height='8'>\
               <clipPath id='c'><path d='M2 2H3.5H5V5H2Z'/></clipPath>\
               <rect width='8' height='8' clip-path='url(#c)'/></svg>";
    let drawing = read(one);
    let (total, least) = clipped_work(&drawing, region(0, 0, 8, 8), region(0, 0, 8, 8));
    assert_work(one, (8, 8), total + OP, least + OP);
    // Masked out: the fill within an even-odd frame's hole reports cells
    // whose mask is nothing, each paid for, and draws nothing.
    let out = "<svg xmlns='http://www.w3.org/2000/svg' width='8' height='8'>\
               <clipPath id='c'><path clip-rule='evenodd' d='M0 0 H8 V8 H0 Z M1 1 H7 V7 H1 Z'/>\
               </clipPath><rect x='2' y='2' width='4' height='4' clip-path='url(#c)'/></svg>";
    let drawing = read(out);
    let (total, least) = clipped_work(&drawing, region(0, 0, 8, 8), region(1, 1, 7, 7));
    assert_work(out, (8, 8), total + OP, least + OP);
    assert!(draw(out, 8, 8).bgra.iter().all(|&b| b == 0));
    // Many shapes: each pays its own region, not the mask's.
    let mut rects = String::new();
    for i in 0..20 {
        rects.push_str(&format!(
            "<rect x='{}' y='{}' width='1.5' height='1'/>",
            3 * i,
            i % 6
        ));
    }
    let many = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='64' height='8'>\
         <clipPath id='c'>{rects}</clipPath><rect width='64' height='8' clip-path='url(#c)'/></svg>"
    );
    let drawing = read(&many);
    let (total, least) = clipped_work(&drawing, region(0, 0, 64, 8), region(0, 0, 64, 8));
    // 512 pixels cleared, not 64.
    assert_work(&many, (64, 8), total + OP, least + OP);
    // Two uses and three, nested groups' and the shape's own.
    for markup in [MASKED_TWO, MASKED_THREE] {
        let markup = svg(16, 8, markup);
        let drawing = read(&markup);
        let (total, least) = clipped_work(&drawing, region(0, 0, 16, 8), region(0, 0, 16, 8));
        assert_work(&markup, (16, 8), total + OP, least + OP);
    }
}

/// Clips of 0 to 12, all, and 4 to 16 across: through the first and the
/// last, or all three, 4 to 12 is drawn. Rectangles, and the same drawn
/// with a fifth corner, so masked.
const NESTED_TWO: &str = "<clipPath id='a'><rect width='12' height='8'/></clipPath>\
     <clipPath id='c'><rect x='4' width='12' height='8'/></clipPath>\
     <g clip-path='url(#a)'><rect width='16' height='8' fill='black' clip-path='url(#c)'/></g>";
const NESTED_THREE: &str = "<clipPath id='a'><rect width='12' height='8'/></clipPath>\
     <clipPath id='b'><rect width='16' height='8'/></clipPath>\
     <clipPath id='c'><rect x='4' width='12' height='8'/></clipPath>\
     <g clip-path='url(#a)'><g clip-path='url(#b)'><rect width='16' height='8' fill='black' \
     clip-path='url(#c)'/></g></g>";
const MASKED_TWO: &str = "<clipPath id='a'><path d='M0 0H6H12V8H0Z'/></clipPath>\
     <clipPath id='c'><path d='M4 0H10H16V8H4Z'/></clipPath>\
     <g clip-path='url(#a)'><rect width='16' height='8' fill='black' clip-path='url(#c)'/></g>";
const MASKED_THREE: &str = "<clipPath id='a'><path d='M0 0H6H12V8H0Z'/></clipPath>\
     <clipPath id='b'><path d='M0 0H8H16V8H0Z'/></clipPath>\
     <clipPath id='c'><path d='M4 0H10H16V8H4Z'/></clipPath>\
     <g clip-path='url(#a)'><g clip-path='url(#b)'><rect width='16' height='8' fill='black' \
     clip-path='url(#c)'/></g></g>";

#[test]
fn every_use_of_a_clip_is_its_own_coverage() {
    // The second use covers all, the third less: what it does not cover
    // is not the second's.
    for (markup, uses) in [
        (NESTED_TWO, 2),
        (NESTED_THREE, 3),
        (MASKED_TWO, 2),
        (MASKED_THREE, 3),
    ] {
        let drawing = read(&svg(16, 8, markup));
        assert_eq!(drawing.clip_uses(first_shape(&drawing).clip).len(), uses);
        let got = drawn(&drawing, 16, 8);
        for y in 0..8 {
            for x in 0..16 {
                let alpha = if (4..12).contains(&x) { 255 } else { 0 };
                assert_eq!(px(&got, x, y)[3], alpha, "{uses} uses: {x}, {y}");
            }
        }
    }
}

/// The least term a drawing paints in.
fn least_term(drawing: &Drawing, width: usize, height: usize) -> usize {
    let (mut lo, mut hi) = (0usize, 64 << 20);
    while lo < hi {
        let mid = (lo + hi) / 2;
        let term = Budget::new(mid).unwrap();
        let mut work = WORK;
        if paint(
            drawing,
            width,
            height,
            &term,
            &mut work,
            &AtomicBool::new(false),
        )
        .is_ok()
        {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    lo
}

#[test]
fn a_drawing_holds_its_pixels_its_rasterizers_room_and_its_layers_and_masks() {
    let scratch = Rasterizer::new()
        .with_edge_limit(MAX_EDGES)
        .scratch_bound(8);
    let bare = least_term(&read(SMALL), 8, 8);
    assert_eq!(bare - Budget::metadata_bytes(), 8 * 8 * 4 + scratch);
    // A layer over the group's 4 by 4 pixels and a pixel about them: 6 by
    // 6, 4 bytes each; a mask over the clip's 2 by 2 and its pixel about,
    // 4 by 4, a byte each; and of two clips, over where both reach, as
    // much again for the second while it is made.
    let layered = "<svg xmlns='http://www.w3.org/2000/svg' width='8' height='8'>\
                   <g opacity='0.5'><rect x='2' y='2' width='4' height='4' fill='black'/>\
                   <rect x='2' y='2' width='3' height='3' fill='white'/></g></svg>";
    assert_eq!(least_term(&read(layered), 8, 8) - bare, 6 * 6 * 4);
    let clipped = "<svg xmlns='http://www.w3.org/2000/svg' width='8' height='8'>\
                   <clipPath id='c'><path d='M3 3H4H5V5H3Z'/></clipPath>\
                   <rect width='8' height='8' fill='black' clip-path='url(#c)'/></svg>";
    assert_eq!(least_term(&read(clipped), 8, 8) - bare, 4 * 4);
    // A rectangle's clip holds no mask.
    let boxed = clipped.replace(
        "<path d='M3 3H4H5V5H3Z'/>",
        "<rect x='3' y='3' width='2' height='2'/>",
    );
    assert_eq!(least_term(&read(&boxed), 8, 8), bare);
    let nested = "<svg xmlns='http://www.w3.org/2000/svg' width='8' height='8'>\
                  <clipPath id='a'><path d='M2 2H4H6V6H2Z'/></clipPath>\
                  <clipPath id='b'><path d='M3 3H4H5V5H3Z'/></clipPath>\
                  <g clip-path='url(#a)'><rect width='8' height='8' fill='black' \
                  clip-path='url(#b)'/></g></svg>";
    // (1..7) of the first by (2..6) of the second: 4 by 4.
    assert_eq!(least_term(&read(nested), 8, 8) - bare, 2 * 4 * 4);
    // Short of both the layer's room and its work, its work is refused
    // first: it is charged before its pixels are held.
    let drawing = read(layered);
    let term = Budget::new(least_term(&drawing, 8, 8) - 1).unwrap();
    let mut work = 64 + OP + 6 * 6 * 2 - 1;
    assert_eq!(
        paint(&drawing, 8, 8, &term, &mut work, &AtomicBool::new(false)).err(),
        Some(Error::Work)
    );
    let mut work = WORK;
    assert_eq!(
        paint(&drawing, 8, 8, &term, &mut work, &AtomicBool::new(false)).err(),
        Some(Error::Memory)
    );
    // Refused, its charges are all returned.
    let term = Budget::new(bare - 1).unwrap();
    let mut work = WORK;
    assert_eq!(
        paint(
            &read(SMALL),
            8,
            8,
            &term,
            &mut work,
            &AtomicBool::new(false)
        )
        .err(),
        Some(Error::Memory)
    );
    assert_eq!(term.used(), Budget::metadata_bytes());
}

#[test]
fn a_fill_past_the_edge_bound_refuses_the_drawing() {
    // A zigzag of more edges than `MAX_EDGES`, all within the picture.
    let mut d = String::from("M0 0");
    for i in 0..(MAX_EDGES + 8) {
        let x = if i % 2 == 0 { 63.0 } else { 1.0 };
        d.push_str(&format!(
            " L{x} {:.4}",
            63.0 * (i as f64) / (MAX_EDGES as f64 + 8.0)
        ));
    }
    let drawing = read(&format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='64' height='64'><path d='{d}'/></svg>"
    ));
    let term = Budget::new(64 << 20).unwrap();
    let mut work = WORK;
    assert_eq!(
        paint(&drawing, 64, 64, &term, &mut work, &AtomicBool::new(false)).err(),
        Some(Error::Edges)
    );
    assert_eq!(term.used(), Budget::metadata_bytes());
}

#[test]
fn sizes_out_of_range_and_a_cancel_are_refused() {
    let drawing = read(SMALL);
    let term = Budget::new(64 << 20).unwrap();
    for (w, h) in [(0, 8), (8, 0), (8193, 1), (8192, 2049)] {
        let mut work = WORK;
        assert_eq!(
            paint(&drawing, w, h, &term, &mut work, &AtomicBool::new(false)).err(),
            Some(Error::Size),
            "{w}x{h}"
        );
    }
    let mut work = WORK;
    assert_eq!(
        paint(&drawing, 8, 8, &term, &mut work, &AtomicBool::new(true)).err(),
        Some(Error::Cancelled)
    );
    assert_eq!(term.used(), Budget::metadata_bytes());
}

/// Drawings built to cost more than they are charged: each a function
/// of the picture's side, returning its markup.
/// A drawing's markup for a picture's side.
type Make = fn(usize) -> String;

const HOSTILE: &[(&str, Make)] = &[
    ("faint fills", |n| {
        let rect = format!("<rect width='{n}' height='{n}' fill-opacity='0.004'/>");
        svg_square(n, &rect.repeat(100))
    }),
    ("fills of no level", |n| {
        let rect = format!("<rect width='{n}' height='{n}'/>");
        svg_square(
            n,
            &format!("<g fill-opacity='0.0019'>{}</g>", rect.repeat(16_000)),
        )
    }),
    ("fills masked out", |n| {
        let frame = format!(
            "<clipPath id='c'><path clip-rule='evenodd' d='M0 0 H{n} V{n} H0 Z M1 1 H{m} V{m} \
             H1 Z'/></clipPath>",
            m = n - 1
        );
        let rect = format!(
            "<rect x='2' y='2' width='{w}' height='{w}' clip-path='url(#c)'/>",
            w = n - 4
        );
        svg_square(n, &format!("{frame}{}", rect.repeat(50)))
    }),
    ("a clip of many shapes", |n| {
        let mut rects = String::new();
        for i in 0..30_000 {
            rects.push_str(&format!("<path d='M{} {}h1v1h-1z'/>", i % n, (i / n) % n));
        }
        svg_square(
            n,
            &format!("<clipPath id='c'>{rects}</clipPath><rect width='{n}' height='{n}' clip-path='url(#c)'/>"),
        )
    }),
    ("a clip of many whole shapes", |n| {
        let rect = format!("<rect width='{n}' height='{n}'/>");
        svg_square(
            n,
            &format!(
                "<clipPath id='c'>{}</clipPath><rect width='{n}' height='{n}' clip-path='url(#c)'/>",
                rect.repeat(200)
            ),
        )
    }),
    ("many small fills", |n| {
        let mut rects = String::new();
        for i in 0..16_000 {
            rects.push_str(&format!(
                "<path d='M{} {}h.5v.5h-.5z'/>",
                (i * 7) % n,
                (i / n * 3) % n
            ));
        }
        svg_square(n, &rects)
    }),
    ("layers", |n| {
        let group = format!(
            "<g opacity='0.5'><rect width='{n}' height='{n}'/><rect width='1' height='1'/></g>"
        );
        svg_square(n, &group.repeat(40))
    }),
    ("specks filled", |n| {
        let specks = format!("<path d='M0 0h.001v.001zM{n} {n}h-.001v-.001z'/>");
        svg_square(n, &specks.repeat(16_000))
    }),
    ("specks stroked", |n| {
        let specks = format!("<path d='M0 0h.001v.001zM{n} {n}h-.001v-.001z'/>");
        svg_square(
            n,
            &format!(
                "<g fill='none' stroke='black' stroke-width='.001'>{}</g>",
                specks.repeat(16_000)
            ),
        )
    }),
    ("masked fills", |n| {
        let rect = format!(
            "<path d='M-5 -5H{m}V{m}H-5z' clip-path='url(#c)'/>",
            m = n + 5
        );
        svg_square(
            n,
            &format!(
                "<clipPath id='c'><path d='M0 0H{h}H{n}V{n}H0Z'/></clipPath>{}",
                rect.repeat(100),
                h = n / 2
            ),
        )
    }),
    ("masked strokes", |n| {
        let line = format!(
            "<path d='M-5 {h}H{m}' fill='none' stroke='black' stroke-width='{w}' \
             stroke-opacity='0.5' clip-path='url(#c)'/>",
            h = n / 2,
            m = n + 5,
            w = 2 * n
        );
        svg_square(
            n,
            &format!(
                "<clipPath id='c'><path d='M0 0H{h}H{n}V{n}H0Z'/></clipPath>{}",
                line.repeat(100),
                h = n / 2
            ),
        )
    }),
    ("fills through a rectangle", |n| {
        let rect = format!(
            "<path d='M-5 -5H{m}V{m}H-5z' clip-path='url(#c)'/>",
            m = n + 5
        );
        svg_square(
            n,
            &format!(
                "<clipPath id='c'><rect x='0.5' y='0.5' width='{w}' height='{w}'/></clipPath>{}",
                rect.repeat(100),
                w = n - 1
            ),
        )
    }),
    ("strokes through a rectangle", |n| {
        let line = format!(
            "<path d='M-5 {h}H{m}' fill='none' stroke='black' stroke-width='{w}' \
             stroke-opacity='0.5' clip-path='url(#c)'/>",
            h = n / 2,
            m = n + 5,
            w = 2 * n
        );
        svg_square(
            n,
            &format!(
                "<clipPath id='c'><rect x='0.5' y='0.5' width='{w}' height='{w}'/></clipPath>{}",
                line.repeat(100),
                w = n - 1
            ),
        )
    }),
    ("fills through a narrow rectangle", |n| {
        // Each row three cells, the clip's sides cutting two.
        let rect = format!(
            "<path d='M-5 -5H{m}V{m}H-5z' fill-opacity='0.5' clip-path='url(#c)'/>",
            m = n + 5
        );
        svg_square(
            n,
            &format!(
                "<clipPath id='c'><rect x='10.5' width='2.25' height='{n}'/></clipPath>{}",
                rect.repeat(200)
            ),
        )
    }),
    ("strokes through a narrow rectangle", |n| {
        let line = format!(
            "<path d='M-5 {h}H{m}' fill='none' stroke='black' stroke-width='{w}' \
             stroke-opacity='0.5' clip-path='url(#c)'/>",
            h = n / 2,
            m = n + 5,
            w = 2 * n
        );
        svg_square(
            n,
            &format!(
                "<clipPath id='c'><rect x='10.5' width='2.25' height='{n}'/></clipPath>{}",
                line.repeat(200)
            ),
        )
    }),
    ("slivers", |n| {
        // Every row a span: half-pixel gaps between slivers 1.5 wide.
        let mut d = String::new();
        for i in 0..n / 2 {
            d.push_str(&format!("M{} 0h1.5V{n}h-1.5z", 2 * i));
        }
        let path = format!("<path d='{d}'/>");
        svg_square(n, &format!("<g fill-opacity='0.5'>{}</g>", path.repeat(40)))
    }),
    ("radial gradients", |n| {
        let mut stops = String::new();
        for i in 0..16 {
            stops.push_str(&format!(
                "<stop offset='{}' stop-color='#{:02x}4080'/>",
                f64::from(i) / 15.0,
                i * 16
            ));
        }
        svg_square(
            n,
            &format!(
                "<radialGradient id='g' fx='0.3' fy='0.4' fr='0.05'>{stops}</radialGradient>{}",
                format!("<rect width='{n}' height='{n}' fill='url(#g)'/>").repeat(4)
            ),
        )
    }),
];

fn svg_square(n: usize, body: &str) -> String {
    format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='{n}' height='{n}' viewBox='0 0 {n} {n}'>\
         {body}</svg>"
    )
}

/// Units each hostile drawing is charged at 64 pixels at least: what a
/// unit of about 5 ns pays for at the time each was measured to take.
const FLOORS: &[(&str, u64)] = &[
    ("faint fills", 100 * 64 * 64),
    ("fills of no level", 16_000 * 32 + 64 * 64),
    ("fills masked out", 50 * 62 * 62),
    ("a clip of many shapes", 30_000 * 32),
    ("a clip of many whole shapes", 200 * 64 * 64),
    ("many small fills", 16_000 * 32),
    ("layers", 40 * 2 * 64 * 64),
    ("specks filled", 16_000 * (32 + 64)),
    ("specks stroked", 16_000 * (32 + 5 * 64)),
    ("masked fills", 100 * 64 * 64),
    ("masked strokes", 100 * 64 * 64),
    ("fills through a rectangle", 100 * 63 * 63),
    ("strokes through a rectangle", 100 * 63 * 63),
    ("fills through a narrow rectangle", 200 * 3 * 64),
    ("strokes through a narrow rectangle", 200 * 3 * 64),
    ("slivers", 40 * 64 * 64),
    ("radial gradients", 4 * 24 * 64 * 64),
];

fn hostile_work(markup: &str, n: usize) -> (u64, std::time::Duration) {
    let drawing =
        td_svg::parse(markup, &Budget::new(256 << 20).unwrap(), Options::default()).unwrap();
    let term = Budget::new(256 << 20).unwrap();
    let mut work = u64::MAX;
    let start = std::time::Instant::now();
    paint(&drawing, n, n, &term, &mut work, &AtomicBool::new(false)).unwrap();
    (u64::MAX - work, start.elapsed())
}

#[test]
fn hostile_drawings_are_charged_at_least_their_floors() {
    for (name, make) in HOSTILE {
        let floor = FLOORS.iter().find(|(n, _)| n == name).unwrap().1;
        let (spent, _) = hostile_work(&make(64), 64);
        assert!(spent >= floor, "{name}: {spent} below {floor}");
    }
}

/// Time a unit over the hostile drawings at 1024 pixels: run with
/// `--release --ignored --test-threads=1 --nocapture`.
#[test]
#[ignore = "times: run alone, with --release"]
fn hostile_drawings_take_at_most_five_ns_a_unit() {
    for (name, make) in HOSTILE {
        let (spent, took) = hostile_work(&make(1024), 1024);
        let ns = took.as_nanos() as f64 / spent as f64;
        println!(
            "{name:28} {spent:>12} units {:>9.1} ms {ns:5.2} ns a unit",
            took.as_secs_f64() * 1e3
        );
        assert!(ns <= 5.0, "{name}: {ns:.2} ns a unit");
    }
}

// ------------------------------------------------- pins, as made

fn fnv(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, &b| {
        (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3)
    })
}

/// Icon-like drawings, each pinned as made at 16 and 24 pixels: a change
/// to any pixel of them is a change to say.
#[test]
fn small_icons_are_pinned_byte_for_byte() {
    let icons = [
        // A document with a folded corner, a stroke and a gradient.
        "<svg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 16 16'>\
         <defs><linearGradient id='g' x1='0' y1='0' x2='0' y2='1'>\
         <stop offset='0' stop-color='#fafafa'/><stop offset='1' stop-color='#c0c0c0'/></linearGradient></defs>\
         <path d='M3 1.5 H10 L13 4.5 V14.5 H3 Z' fill='url(#g)' stroke='#555' stroke-linejoin='round'/>\
         <path d='M10 1.5 V4.5 H13' fill='none' stroke='#555'/></svg>",
        // A clipped circle under a group opacity, and a round-capped check.
        "<svg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 24 24'>\
         <clipPath id='c'><rect x='2' y='2' width='20' height='14'/></clipPath>\
         <g opacity='0.8'><circle cx='12' cy='12' r='9' fill='#3584e4' clip-path='url(#c)'/>\
         <circle cx='12' cy='12' r='9' fill='none' stroke='#1a5fb4' stroke-width='2'/></g>\
         <path d='M7 12 L10.5 15.5 L17 8' fill='none' stroke='white' stroke-width='2.5' \
         stroke-linecap='round'/></svg>",
    ];
    let pins: &[(usize, u64)] = &[
        (16, 16_707_949_432_340_538_313),
        (24, 4_081_578_399_476_203_723),
        (16, 6_737_095_017_768_312_417),
        (24, 5_181_395_785_730_995_237),
    ];
    let mut made = vec![];
    for icon in icons {
        for size in [16, 24] {
            made.push((size, fnv(&draw(icon, size, size).bgra)));
        }
    }
    assert_eq!(made, pins, "pinned as made: {made:?}");
}

#[test]
fn transparent_canvas_uses_the_paint_term() {
    let drawing = read("<svg xmlns='http://www.w3.org/2000/svg' width='1' height='1'/>");
    for attempts in 0..64 {
        let term = Budget::with_reservation_limit(64 << 20, attempts).unwrap();
        let mut work = WORK;
        let success = {
            let paint = td_svg_paint::paint_onto(
                &drawing,
                (1, 1),
                (1.0, 1.0),
                &term,
                &mut work,
                &AtomicBool::new(false),
            );
            match paint {
                Err(Error::Memory) => false,
                Ok(image) => {
                    assert!(attempts > 0);
                    assert_eq!(image.bgra, [0; 4]);
                    true
                }
                Err(other) => panic!("unexpected paint refusal: {other:?}"),
            }
        };
        assert_eq!(term.used(), Budget::metadata_bytes());
        if success {
            return;
        }
    }
    panic!("paint did not complete within the reservation sweep");
}

#[test]
fn clipped_fills_strokes_and_masks_spend_the_paint_term() {
    let drawing = read(
        "<svg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 24 24'>
          <defs>
            <clipPath id='box'><rect x='2.5' y='3.5' width='17.75' height='16'/></clipPath>
            <clipPath id='disc'><circle cx='12' cy='12' r='6.75'/></clipPath>
          </defs>
          <g clip-path='url(#box)'>
            <path d='M0 0 L24 9 L0 24 Z' fill='red'/>
            <path d='M0 20 L24 6 M8 8 L8 8' fill='none' stroke='blue'
              stroke-width='2' stroke-linecap='square'/>
          </g>
          <path clip-path='url(#disc)' d='M7 7 L19 12 L8 18 Z' fill='green'/>
        </svg>",
    );
    let expected = drawn(&drawing, 24, 24);
    assert!(expected.bgra.iter().any(|&b| b != 0));
    for attempts in 0..128 {
        let term = Budget::with_reservation_limit(64 << 20, attempts).unwrap();
        let mut work = WORK;
        let finished = {
            match paint(&drawing, 24, 24, &term, &mut work, &AtomicBool::new(false)) {
                Ok(image) => {
                    assert_eq!(image.bgra.as_slice(), expected.bgra.as_slice());
                    true
                }
                Err(Error::Memory) => false,
                Err(other) => panic!("unexpected paint refusal: {other:?}"),
            }
        };
        assert_eq!(term.used(), Budget::metadata_bytes());
        if finished {
            assert!(attempts > 1);
            return;
        }
    }
    panic!("clipped drawing did not finish within the reservation sweep");
}

/// `paint_onto` fits the drawing to a fractional box and stretches the
/// box onto whole pixels per axis, its viewBox mapped before the stretch:
/// a box filled edge to edge fills every pixel, where `paint` at those
/// pixels letterboxes it.
#[test]
fn paint_onto_stretches_a_fractional_box_onto_whole_pixels() {
    let onto = |markup: &str, pixels: (usize, usize), onto: (f32, f32)| {
        let term = Budget::new(64 << 20).unwrap();
        let mut work = WORK;
        let out = td_svg_paint::paint_onto(
            &read(markup),
            pixels,
            onto,
            &term,
            &mut work,
            &AtomicBool::new(false),
        )
        .unwrap();
        out.bgra.chunks(4).map(|p| p[3]).collect::<Vec<_>>()
    };
    let doc = |view_box: &str, rect: &str| {
        format!("<svg xmlns='http://www.w3.org/2000/svg' viewBox='{view_box}'>{rect}</svg>")
    };
    for (markup, pixels, box_) in [
        (
            doc("0 0 1.5 100", "<rect width='1.5' height='100'/>"),
            (2, 100),
            (1.5, 100.0),
        ),
        (
            doc("0 0 10 7.5", "<rect width='10' height='7.5'/>"),
            (10, 8),
            (10.0, 7.5),
        ),
        (
            doc(
                "1000 500 7.5 12",
                "<rect x='1000' y='500' width='7.5' height='12'/>",
            ),
            (8, 12),
            (7.5, 12.0),
        ),
    ] {
        let alpha = onto(&markup, pixels, box_);
        assert!(alpha.iter().all(|a| *a == 255), "{markup}");
        // Fitted to the pixels instead, it is letterboxed.
        let fitted = onto(&markup, pixels, (pixels.0 as f32, pixels.1 as f32));
        assert!(fitted.iter().any(|a| *a < 255), "{markup}");
    }
}

static UNLIMITED: td_alloc::Alloc = td_alloc::Alloc::UNLIMITED;
