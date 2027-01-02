#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]
use td_alloc::Budget;
use td_svg::*;

fn budget() -> Budget {
    Budget::with_reservation_limit(256 << 20, usize::MAX).unwrap()
}

fn read(markup: &str) -> Drawing {
    parse(markup, &budget(), Options::default()).unwrap()
}

fn refused(markup: &str) -> Error {
    match parse(markup, &budget(), Options::default()) {
        Ok(_) => panic!("read: {}", &markup[..markup.len().min(200)]),
        Err(error) => error,
    }
}

fn svg(body: &str) -> String {
    format!("<svg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 100 100'>{body}</svg>")
}

#[test]
fn object_bounds_charge_even_a_refused_text_run() {
    let b = budget();
    let mut markup = String::from("<svg><text>");
    markup.push_str(&"A".repeat(MAX_BOUNDS_WORK as usize));
    markup.push_str("</text></svg>");
    let doc = td_html::document::parse(&markup).unwrap();
    let mut elements = doc.nodes().filter(|(_, node)| {
        node.element()
            .is_some_and(|e| e.namespace == td_html::document::Namespace::Svg)
    });
    let (svg, _) = elements.next().unwrap();
    assert_eq!(object_bounds(&doc, svg, &b, None).0.unwrap(), None);
    let (label, _) = elements.next().unwrap();
    let (result, spent) = object_bounds(&doc, label, &b, None);
    assert!(matches!(result, Err(Error::Limit(Limit::Work))));
    assert_eq!(spent, MAX_BOUNDS_WORK);
}

#[test]
fn empty_label_size_charges_only_the_properties_it_needs() {
    let b = budget();
    let huge = "a".repeat(MAX_BOUNDS_WORK as usize);
    let doc = td_html::document::parse(&format!(
        "<svg><text font-size='12' style='font-size:9px' text-anchor='{huge}'></text>\
         <text font-size='{huge}'></text></svg>"
    ))
    .unwrap();
    let mut labels = doc
        .nodes()
        .filter_map(|(_, node)| node.element())
        .filter(|e| e.name.as_str() == "text");
    let (answer, spent) = label_font_size(labels.next().unwrap(), &b, None);
    assert_eq!(answer.unwrap(), 9.);
    assert!(spent > 0 && spent < MAX_BOUNDS_WORK);
    let (answer, spent) = label_font_size(labels.next().unwrap(), &b, None);
    assert!(matches!(answer, Err(Error::Limit(Limit::Work))));
    assert_eq!(spent, MAX_BOUNDS_WORK);
}

#[test]
fn labels_do_not_supply_clip_shapes_even_with_a_face() {
    let markup = svg("<defs><text id='word'>A</text></defs>\
        <clipPath id='c'><text>A</text><use href='#word'/><rect width='3' height='4'/></clipPath>\
        <rect width='10' height='10' clip-path='url(#c)'/>");
    let drawing = parse(&markup, &budget(), label_options()).unwrap();
    let uses = clip_uses(&drawing, &shapes(&drawing)[0]);
    let clip = drawing.clip(uses[0].clip).unwrap();
    let parts = drawing.clip_shapes(clip.shapes);
    assert_eq!(parts.len(), 1);
}

fn label_options() -> Options {
    static FACE: LabelFace = {
        let mut face = [[0; 16]; 95];
        face[(b'A' - b' ') as usize] = [192, 192, 192, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        face[(b'?' - b' ') as usize] = [0xff; 16];
        face
    };
    Options {
        labels: Some(&FACE),
        ..Options::default()
    }
}

#[test]
fn label_sizes_use_page_variables_and_fallbacks_without_inheriting_image_values() {
    let memory = budget();
    let vars = page_variables("--main:.75rem;--px:10;--bad:paint");
    let markup = svg(r#"<style>:root {--main:24px}</style>
        <text y="12" style="font-size:var(--main,8px)">?</text>
        <text y="12" font-size="var(--px, 7)">?</text>
        <text y="12" font-size="6" style="font-size:var(--bad)">?</text>
        <text y="12" style="font-size:var(--missing, var(--main,25%))!important;font-size:20px">?</text>"#);
    let read = |image, max_work| {
        parse_spent_with_properties(
            &markup,
            &memory,
            Options {
                image,
                max_work,
                ..label_options()
            },
            Some(&vars),
        )
    };
    let (inline, spent) = read(false, MAX_WORK);
    let heights = |drawing: &Drawing| {
        shapes(drawing)
            .iter()
            .map(|s| s.bounds.height)
            .collect::<Vec<_>>()
    };
    assert_eq!(heights(&inline.unwrap()), [12., 10., 6., 12.]);
    assert_eq!(heights(&read(true, MAX_WORK).0.unwrap()), [8., 7., 6., 4.]);
    assert!(matches!(read(false,spent-1),(Err(Error::Limit(Limit::Work)),n) if n==spent-1));
}

#[test]
fn labels_in_a_switch_require_a_face_and_reuse_geometry_across_uses() {
    let markup = svg(r##"<defs><text id="word" x="2" y="13">ñ</text></defs>
      <switch><text>🧶</text><rect width="2" height="1"/></switch>
      <use href="#word"/><use href="#word" x="10" fill="blue"/>
      <text visibility="hidden">A</text><text font-size="0">A</text>"##);
    let off = shapes(&read(&markup));
    assert_eq!(off.len(), 1);
    assert_eq!(off[0].bounds.width, 2.);
    let drawing = parse(&markup, &budget(), label_options()).unwrap();
    let shapes = shapes(&drawing);
    assert_eq!(shapes.len(), 3);
    assert_eq!(shapes[0].bounds.width, 8.);
    assert_eq!(shapes[1].path, shapes[2].path);
    assert_ne!(shapes[1].transform, shapes[2].transform);
    assert_eq!(shapes[2].fill.unwrap().paint, Paint::Color(BLUE));
}

#[test]
fn labels_charge_the_face_and_leave_the_rest_of_the_drawing_at_the_cell_bound() {
    let markup = svg(&format!(
        "<text>{}</text><text>{}</text><rect width='2' height='1'/>",
        "A".repeat(MAX_LABEL_CELLS),
        "A".repeat(MAX_LABEL_CELLS + 1)
    ));
    let (read, spent) = parse_spent(&markup, &budget(), label_options());
    let drawing = read.unwrap();
    assert_eq!(shapes(&drawing).len(), 2);
    assert_eq!(shapes(&drawing)[0].path.len as usize, MAX_LABEL_CELLS * 10);
    assert!(spent >= MAX_LABEL_CELLS as u64 * 8 * 16);
    let opts = Options {
        max_work: spent - 1,
        ..label_options()
    };
    let (read, charged) = parse_spent(&markup, &budget(), opts);
    assert!(matches!(read, Err(Error::Limit(Limit::Work))));
    assert_eq!(charged, spent - 1);
}

#[test]
fn labels_draw_at_the_measured_anchor_with_the_shape_paint() {
    let markup = svg(
        r#"<g fill="red"><text x="20" y="10" dx="1" dy="-1" text-anchor="middle" style="font-size: 8px">A<tspan>A</tspan></text></g>"#,
    );
    assert!(shapes(&read(&markup)).is_empty());
    let drawing = parse(&markup, &budget(), label_options()).unwrap();
    let shapes = shapes(&drawing);
    assert_eq!(shapes.len(), 1);
    let label = shapes[0];
    assert_eq!(label.fill.unwrap().paint, Paint::Color(RED));
    // Each A has two leftmost pixels on each of the first three rows,
    // and its rightmost pixel on row four. The run starts at (17,2.5).
    assert_eq!(
        label.bounds,
        Rect {
            x: 17.,
            y: 2.5,
            width: 8.,
            height: 2.
        }
    );
    let path = drawing.segments(label.path);
    assert_eq!(path.len(), 20);
    assert_eq!(path[0], Segment::Move((17., 2.5)));
    assert_eq!(path[2], Segment::Line((18., 4.)));
    assert_eq!(path[5], Segment::Move((20.5, 4.)));
    assert_eq!(path[10], Segment::Move((21., 2.5)));
}

fn shapes(drawing: &Drawing) -> Vec<Shape> {
    drawing
        .ops()
        .iter()
        .filter_map(|op| match op {
            Op::Shape(shape) => Some(*shape),
            _ => None,
        })
        .collect()
}

fn one(body: &str) -> (Drawing, Shape) {
    let drawing = read(&svg(body));
    let shapes = shapes(&drawing);
    assert_eq!(shapes.len(), 1, "{body}");
    let shape = shapes[0];
    (drawing, shape)
}

fn path_of(body: &str) -> Vec<Segment> {
    let (drawing, shape) = one(body);
    drawing.segments(shape.path).to_vec()
}

fn d(data: &str) -> Vec<Segment> {
    let drawing = read(&svg(&format!("<path d='{data}'/>")));
    match shapes(&drawing).first() {
        Some(shape) => drawing.segments(shape.path).to_vec(),
        None => Vec::new(),
    }
}

/// Everything a drawing holds, for comparing two.
fn dump(drawing: &Drawing) -> String {
    let mut out = format!("{:?}\n", drawing.viewport());
    for op in drawing.ops() {
        out.push_str(&format!("{op:?}\n"));
        if let Op::Shape(shape) = op {
            out.push_str(&format!("{:?}\n", drawing.segments(shape.path)));
            out.push_str(&format!("{:?}\n", drawing.clip_uses(shape.clip)));
            if let Some(stroke) = shape.stroke {
                out.push_str(&format!("{:?}\n", drawing.dashes(stroke.dashes)));
            }
        }
    }
    let mut index = 0;
    while let Some(gradient) = drawing.gradient(index) {
        out.push_str(&format!(
            "{gradient:?} {:?}\n",
            drawing.stops(gradient.stops)
        ));
        index += 1;
    }
    let mut index = 0;
    while let Some(clip) = drawing.clip(index) {
        out.push_str(&format!("{clip:?}\n"));
        for shape in drawing.clip_shapes(clip.shapes) {
            out.push_str(&format!("{shape:?} {:?}\n", drawing.segments(shape.path)));
        }
        index += 1;
    }
    out
}

fn close(a: f32, b: f32) -> bool {
    (a - b).abs() < 1e-3
}

fn near(a: Point, b: Point) -> bool {
    close(a.0, b.0) && close(a.1, b.1)
}

fn end(segment: &Segment) -> Option<Point> {
    match *segment {
        Segment::Move(p) | Segment::Line(p) | Segment::Quad(_, p) | Segment::Cubic(_, _, p) => {
            Some(p)
        }
        Segment::Close => None,
    }
}

const RED: Rgba = Rgba {
    red: 255,
    green: 0,
    blue: 0,
    alpha: 255,
};
const BLUE: Rgba = Rgba {
    red: 0,
    green: 0,
    blue: 255,
    alpha: 255,
};
const GREEN: Rgba = Rgba {
    red: 0,
    green: 128,
    blue: 0,
    alpha: 255,
};

fn fill_color(shape: &Shape) -> Option<Rgba> {
    match shape.fill?.paint {
        Paint::Color(color) => Some(color),
        Paint::Gradient(_) => None,
    }
}

// The elements.

/// Each basic shape is its path in user units; a rect, circle or
/// ellipse of no size draws nothing.
#[test]
fn the_basic_shapes_are_their_paths() {
    use Segment::*;
    assert_eq!(
        path_of("<rect x='1' y='2' width='10' height='20'/>"),
        [
            Move((1.0, 2.0)),
            Line((11.0, 2.0)),
            Line((11.0, 22.0)),
            Line((1.0, 22.0)),
            Close
        ]
    );
    // One radius is both; each at most half its side.
    let rounded = path_of("<rect width='10' height='4' rx='3'/>");
    assert_eq!(rounded[0], Move((3.0, 0.0)));
    assert_eq!(rounded[1], Line((7.0, 0.0)));
    assert!(
        matches!(rounded[2], Cubic(_, _, (10.0, 2.0))),
        "{rounded:?}"
    );
    assert_eq!(rounded.len(), 10);
    let circle = path_of("<circle cx='50' cy='50' r='10'/>");
    assert_eq!(circle.len(), 6);
    assert_eq!(circle[0], Move((60.0, 50.0)));
    let ellipse = path_of("<ellipse cx='0' cy='0' rx='4'/>");
    assert_eq!(ellipse[0], Move((4.0, 0.0)));
    assert!(matches!(ellipse[1], Cubic(_, _, (0.0, 4.0))), "{ellipse:?}");
    assert_eq!(
        path_of("<line x1='1' y1='2' x2='3' y2='4' stroke='red'/>"),
        [Move((1.0, 2.0)), Line((3.0, 4.0))]
    );
    // An odd last number is dropped; a polygon closes.
    assert_eq!(
        path_of("<polyline points='0,0 10,0 10 10 5'/>"),
        [Move((0.0, 0.0)), Line((10.0, 0.0)), Line((10.0, 10.0))]
    );
    assert_eq!(
        path_of("<polygon points='0,0 10,0 10,10'/>"),
        [
            Move((0.0, 0.0)),
            Line((10.0, 0.0)),
            Line((10.0, 10.0)),
            Close
        ]
    );
    for nothing in [
        "<rect width='0' height='10'/>",
        "<rect width='10'/>",
        "<circle r='0'/>",
        "<circle r='-1'/>",
        "<ellipse rx='0' ry='3'/>",
        "<path d=''/>",
        "<path d='M 1 1'/>",
        "<polygon points='1'/>",
    ] {
        assert!(read(&svg(nothing)).ops().is_empty(), "{nothing}");
    }
}

/// A shape's bounding box is its geometry's, a curve's by its extremes.
#[test]
fn a_shapes_bounds_are_its_geometrys() {
    let (_, circle) = one("<circle cx='50' cy='40' r='10'/>");
    let b = circle.bounds;
    assert!(close(b.x, 40.0) && close(b.y, 30.0), "{b:?}");
    assert!(close(b.width, 20.0) && close(b.height, 20.0), "{b:?}");
    // The control point at y=-10 is past the curve's top, at y=-5.
    let (_, quad) = one("<path d='M0 0 Q 5 -10 10 0'/>");
    assert!(close(quad.bounds.y, -5.0), "{:?}", quad.bounds);
    assert!(close(quad.bounds.height, 5.0), "{:?}", quad.bounds);
    let (_, cubic) = one("<path d='M0 0 C 0 -10 10 -10 10 0'/>");
    assert!(close(cubic.bounds.y, -7.5), "{:?}", cubic.bounds);
}

/// Unknown and refused elements draw nothing; a `switch` its first
/// child; an `a` its children, as a group.
#[test]
fn only_the_subset_is_drawn() {
    let rect = "<rect width='1' height='1'/>";
    for skipped in [
        "text",
        "image",
        "foreignObject",
        "script",
        "filter",
        "mask",
        "pattern",
        "marker",
        "defs",
        "symbol",
        "clipPath",
        "linearGradient",
        "unknown",
    ] {
        let markup = svg(&format!("<{skipped}>{rect}</{skipped}>"));
        assert!(read(&markup).ops().is_empty(), "{skipped}");
    }
    assert_eq!(
        shapes(&read(&svg(&format!("<a href='#x'>{rect}</a>")))).len(),
        1
    );
    let switch = read(&svg(&format!(
        "<switch><g>{rect}</g><rect width='2' height='2'/></switch>"
    )));
    assert_eq!(shapes(&switch).len(), 1);
    assert!(close(shapes(&switch)[0].bounds.width, 1.0));
}

// Attributes and properties.

/// The painting properties, each read into the shape.
#[test]
fn the_painting_properties_are_read() {
    let (_, shape) = one(
        "<path d='M0 0 L 10 0 L 10 10 Z' fill='red' fill-opacity='0.5' fill-rule='evenodd' \
         stroke='#00f' stroke-width='3' stroke-opacity='50%' stroke-linejoin='round' \
         stroke-linecap='square' stroke-miterlimit='7' stroke-dashoffset='2'/>",
    );
    let fill = shape.fill.unwrap();
    assert_eq!(fill.paint, Paint::Color(RED));
    assert_eq!(fill.rule, FillRule::EvenOdd);
    assert!(close(fill.opacity, 0.5));
    let stroke = shape.stroke.unwrap();
    assert_eq!(stroke.paint, Paint::Color(BLUE));
    assert!(close(stroke.width, 3.0));
    assert!(close(stroke.opacity, 0.5));
    assert_eq!(stroke.join, Join::Round);
    assert_eq!(stroke.cap, Cap::Square);
    assert!(close(stroke.miter_limit, 7.0));
    assert!(close(stroke.dash_offset, 2.0));
    // The defaults: black fill, no stroke.
    let (_, plain) = one("<rect width='1' height='1'/>");
    assert_eq!(fill_color(&plain), Some(Rgba::BLACK));
    assert_eq!(plain.fill.unwrap().rule, FillRule::NonZero);
    assert!(plain.stroke.is_none());
    // No fill and no stroke: nothing drawn; a zero width stroke none.
    assert!(read(&svg("<rect width='1' height='1' fill='none'/>"))
        .ops()
        .is_empty());
    assert!(read(&svg(
        "<rect width='1' height='1' fill='none' stroke='red' stroke-width='0'/>"
    ))
    .ops()
    .is_empty());
    // An invalid value is ignored.
    let (_, kept) =
        one("<rect width='1' height='1' fill='nonsense' stroke-width='-2' stroke='red'/>");
    assert_eq!(fill_color(&kept), Some(Rgba::BLACK));
    assert!(close(kept.stroke.unwrap().width, 1.0));
    // A percentage stroke is of the viewport's diagonal over √2.
    let (_, percent) = one("<rect width='1' height='1' stroke='red' stroke-width='10%'/>");
    assert!(close(percent.stroke.unwrap().width, 10.0));
}

/// A dash array of an odd count is repeated to an even one; all zero,
/// or a negative value, is solid.
#[test]
fn a_dash_array_is_even_and_positive() {
    let dashes = |value: &str| {
        let (drawing, shape) = one(&format!(
            "<path d='M0 0 H 10' stroke='red' stroke-dasharray='{value}'/>"
        ));
        drawing.dashes(shape.stroke.unwrap().dashes).to_vec()
    };
    assert_eq!(dashes("1 2"), [1.0, 2.0]);
    assert_eq!(dashes("1,2,3"), [1.0, 2.0, 3.0, 1.0, 2.0, 3.0]);
    assert_eq!(dashes("0 0"), [] as [f32; 0]);
    assert_eq!(dashes("1 -2"), [] as [f32; 0]);
    assert_eq!(dashes("none"), [] as [f32; 0]);
}

/// `opacity` on a shape with one paint is the shape's; `display: none`
/// draws nothing below it; `visibility: hidden` hides the shape, a
/// visible child still drawn.
fn assert_targets(drawing: &Drawing, expected: &[Option<u16>]) {
    let actual = shapes(drawing);
    assert_eq!(actual.len(), expected.len());
    for (shape, want) in actual.iter().zip(expected) {
        assert_eq!(shape.target.map(core::num::NonZeroU16::get), *want);
    }
}

#[test]
fn inline_shapes_name_elements_including_the_outermost_use() {
    let markup = svg(r##"<title>Graph</title><!-- label -->
        <defs><g id="a"><circle r="4"/></g><use id="b" href="#a"/></defs>
        <use href="#b"/><rect id="p" width="5" height="5"/>
        <use href="#a"/><rect id="p" width="4" height="4"/>"##);
    let drawing = read(&markup);
    assert_targets(&drawing, &[Some(7), Some(8), Some(9), Some(10)]);
    assert_eq!(drawing.target_count(), 10);
    let image = parse(
        &markup,
        &budget(),
        Options {
            image: true,
            ..Options::default()
        },
    )
    .unwrap();
    assert_targets(&image, &[None; 4]);
    assert_eq!(image.target_count(), 0);
}

#[test]
fn pointer_events_follow_the_cascade_without_changing_ink() {
    let markup = svg("<style>.off { pointer-events:none !important }</style>\
         <g pointer-events='none'><circle r='1'/>\
         <circle style='pointer-events: auto' r='2'/>\
         <circle pointer-events='visiblePainted' r='3'/>\
         <circle pointer-events='typo' r='4'/>\
         <circle pointer-events='initial' r='5'/></g>\
         <circle class='off' style='pointer-events:auto' r='6'/>\
         <circle style='pointer-events:unset' r='7'/>");
    assert_targets(
        &read(&markup),
        &[None, Some(5), Some(6), None, Some(8), None, Some(10)],
    );
}

#[test]
fn opacity_display_and_visibility() {
    let (_, shape) = one("<rect width='1' height='1' opacity='0.25'/>");
    assert!(close(shape.opacity, 0.25));
    assert!(
        read(&svg("<g display='none'><rect width='1' height='1'/></g>"))
            .ops()
            .is_empty()
    );
    let hidden = read(&svg("<g visibility='hidden'><rect width='1' height='1'/>\
         <rect width='2' height='2' visibility='visible'/></g>"));
    assert_eq!(shapes(&hidden).len(), 1);
    assert!(close(shapes(&hidden)[0].bounds.width, 2.0));
}

// Path data.

/// SVG 2's path grammar: absolute and relative, the shorthands, implicit
/// repeats, packed numbers.
#[test]
fn path_data_follows_the_grammar() {
    use Segment::*;
    assert_eq!(
        d("M10 20 l 5 5 h 10 v -5 H 0 V 0 z"),
        [
            Move((10.0, 20.0)),
            Line((15.0, 25.0)),
            Line((25.0, 25.0)),
            Line((25.0, 20.0)),
            Line((0.0, 20.0)),
            Line((0.0, 0.0)),
            Close
        ]
    );
    // A moveto's further pairs are linetos, relative for `m`.
    assert_eq!(
        d("m 1 1 2 2 3 3"),
        [Move((1.0, 1.0)), Line((3.0, 3.0)), Line((6.0, 6.0))]
    );
    // Packed: a sign or second point starts the next number; the last
    // lone coordinate is an error, so its lineto is dropped.
    assert_eq!(
        d("M0,0L10-5.5.5 1e1,2E-1"),
        [Move((0.0, 0.0)), Line((10.0, -5.5)), Line((0.5, 10.0))]
    );
    assert_eq!(
        d("M0,0L10-5.5.5 1e1,2E-1 3"),
        [
            Move((0.0, 0.0)),
            Line((10.0, -5.5)),
            Line((0.5, 10.0)),
            Line((0.2, 3.0))
        ]
    );
    // S reflects the last cubic's second control point, T the last
    // quad's; after another command they start at the current point.
    assert_eq!(
        d("M0 0 C 0 10 10 10 10 0 S 20 -10 20 0"),
        [
            Move((0.0, 0.0)),
            Cubic((0.0, 10.0), (10.0, 10.0), (10.0, 0.0)),
            Cubic((10.0, -10.0), (20.0, -10.0), (20.0, 0.0))
        ]
    );
    assert_eq!(
        d("M0 0 L 5 5 S 10 10 10 0"),
        [
            Move((0.0, 0.0)),
            Line((5.0, 5.0)),
            Cubic((5.0, 5.0), (10.0, 10.0), (10.0, 0.0))
        ]
    );
    assert_eq!(
        d("M0 0 Q 5 10 10 0 T 20 0"),
        [
            Move((0.0, 0.0)),
            Quad((5.0, 10.0), (10.0, 0.0)),
            Quad((15.0, -10.0), (20.0, 0.0))
        ]
    );
    assert_eq!(
        d("M0 0 t 10 0"),
        [Move((0.0, 0.0)), Quad((0.0, 0.0), (10.0, 0.0))]
    );
    // After Z the next command starts at the subpath's start.
    assert_eq!(
        d("M 5 5 L 10 5 Z l 0 5"),
        [
            Move((5.0, 5.0)),
            Line((10.0, 5.0)),
            Close,
            Move((5.0, 5.0)),
            Line((5.0, 10.0))
        ]
    );
}

/// An error ends the path: what parsed before it is drawn, a command
/// short of arguments dropped whole (SVG 2 §9.5.4).
#[test]
fn path_data_draws_up_to_its_first_error() {
    use Segment::*;
    assert_eq!(
        d("M 10 10 L 20 20 L 30 x 40 40"),
        [Move((10.0, 10.0)), Line((20.0, 20.0))]
    );
    assert_eq!(d("M 0 0 L 1 1 2"), [Move((0.0, 0.0)), Line((1.0, 1.0))]);
    assert_eq!(
        d("M 0 0 L 1 1 # L 2 2"),
        [Move((0.0, 0.0)), Line((1.0, 1.0))]
    );
    // It must begin with a moveto.
    assert_eq!(d("L 1 1 M 0 0 L 2 2"), []);
    // Numbers after Z are an error.
    assert_eq!(
        d("M 0 0 L 1 0 Z 4 4"),
        [Move((0.0, 0.0)), Line((1.0, 0.0)), Close]
    );
}

/// An arc is cubics of at most a quarter turn each, ending where it
/// was asked; flags may be packed; a zero radius is a line.
#[test]
fn arcs_are_cubics() {
    use Segment::*;
    let quarter = d("M 10 0 A 10 10 0 0 1 0 10");
    assert_eq!(quarter.len(), 2);
    let Cubic(c1, c2, to) = quarter[1] else {
        panic!("{quarter:?}");
    };
    assert_eq!(to, (0.0, 10.0));
    let k = 0.552_284_8 * 10.0;
    assert!(near(c1, (10.0, k)) && near(c2, (k, 10.0)), "{c1:?} {c2:?}");
    // A half turn is two; packed flags read one digit each.
    let half = d("M 0 0 A5 5 0 1110 0");
    assert_eq!(half.len(), 3, "{half:?}");
    assert_eq!(end(&half[2]), Some((10.0, 0.0)));
    // Radii too small to reach are scaled up.
    let scaled = d("M 0 0 A 1 1 0 0 1 10 0");
    assert_eq!(scaled.len(), 3);
    assert_eq!(
        d("M 0 0 A 0 5 0 0 1 10 0"),
        [Move((0.0, 0.0)), Line((10.0, 0.0))]
    );
    // An arc to where it is draws nothing.
    assert_eq!(
        d("M 3 3 A 5 5 0 0 1 3 3 L 4 4"),
        [Move((3.0, 3.0)), Line((4.0, 4.0))]
    );
}

// Transforms.

fn transform_of(body: &str) -> Transform {
    one(body).1.transform
}

/// The transform list, composed left to right, inside each ancestor's.
#[test]
fn transforms_compose() {
    let rect = "width='1' height='1'";
    let at = |transform: &str, point: Point| {
        transform_of(&format!("<rect {rect} transform='{transform}'/>")).apply(point)
    };
    assert!(near(at("translate(10)", (1.0, 1.0)), (11.0, 1.0)));
    assert!(near(at("translate(10 5)", (1.0, 1.0)), (11.0, 6.0)));
    assert!(near(at("scale(2,3)", (1.0, 1.0)), (2.0, 3.0)));
    assert!(near(at("scale(2)", (1.0, 1.0)), (2.0, 2.0)));
    assert!(near(at("rotate(90)", (1.0, 0.0)), (0.0, 1.0)));
    assert!(near(at("rotate(90 5 5)", (5.0, 0.0)), (10.0, 5.0)));
    assert!(near(at("skewX(45)", (0.0, 1.0)), (1.0, 1.0)));
    assert!(near(at("skewY(45)", (1.0, 0.0)), (1.0, 1.0)));
    assert!(near(at("matrix(1 0 0 1 3 4)", (0.0, 0.0)), (3.0, 4.0)));
    // Left to right: the scale applies first.
    assert!(near(at("translate(10) scale(2)", (1.0, 1.0)), (12.0, 2.0)));
    assert!(near(at("translate(10),scale(2)", (1.0, 1.0)), (12.0, 2.0)));
    // Malformed: the identity.
    for bad in [
        "translate(10",
        "scale()",
        "rotate(1 2)",
        "spin(3)",
        "translate(1) x",
    ] {
        assert_eq!(at(bad, (1.0, 1.0)), (1.0, 1.0), "{bad}");
    }
    let nested = transform_of(&format!(
        "<g transform='translate(10)'><g transform='scale(2)'><rect {rect} \
         transform='translate(1 1)'/></g></g>"
    ));
    assert!(near(nested.apply((0.0, 0.0)), (12.0, 2.0)));
}

/// A nested `svg` maps its viewBox to its viewport, at its x and y.
#[test]
fn a_nested_svg_maps_its_view_box() {
    let at = |aspect: &str, point: Point| {
        transform_of(&format!(
            "<svg x='10' y='20' width='40' height='20' viewBox='0 0 10 10' \
             preserveAspectRatio='{aspect}'><rect width='1' height='1'/></svg>"
        ))
        .apply(point)
    };
    // Meet, centered: a scale of 2, 10 px each side.
    assert!(near(at("xMidYMid", (0.0, 0.0)), (20.0, 20.0)));
    assert!(near(at("xMidYMid meet", (10.0, 10.0)), (40.0, 40.0)));
    assert!(near(at("xMinYMin", (0.0, 0.0)), (10.0, 20.0)));
    assert!(near(at("xMaxYMax", (0.0, 0.0)), (30.0, 20.0)));
    // Slice: a scale of 4, centered vertically.
    assert!(near(at("xMidYMid slice", (0.0, 0.0)), (10.0, 10.0)));
    assert!(near(at("none", (10.0, 10.0)), (50.0, 40.0)));
    // Malformed: the default.
    assert!(near(at("xMidYMid bogus", (0.0, 0.0)), (20.0, 20.0)));
}

// use and symbol.

/// A `use` draws its target at x and y, styled as a child of the `use`;
/// `xlink:href` as `href`; `href` first.
#[test]
fn use_draws_its_target() {
    let drawing = read(&svg("<defs><rect id='r' width='1' height='1'/></defs>\
         <use href='#r' x='5' y='6' fill='red'/>\
         <use xlink:href='#r' x='1'/>\
         <use href='#r' xlink:href='#nothing' x='2'/>"));
    let shapes = shapes(&drawing);
    assert_eq!(shapes.len(), 3);
    assert!(near(shapes[0].transform.apply((0.0, 0.0)), (5.0, 6.0)));
    assert_eq!(fill_color(&shapes[0]), Some(RED));
    assert!(near(shapes[1].transform.apply((0.0, 0.0)), (1.0, 0.0)));
    assert!(near(shapes[2].transform.apply((0.0, 0.0)), (2.0, 0.0)));
    // Its own transform before its x and y.
    let moved = transform_of(
        "<defs><rect id='r' width='1' height='1'/></defs>\
         <use href='#r' x='1' transform='scale(2)'/>",
    );
    assert!(near(moved.apply((0.0, 0.0)), (2.0, 0.0)));
    // An id missing, or not an element of this document: nothing.
    assert!(read(&svg("<use href='#none'/>")).ops().is_empty());
}

/// A `symbol` is drawn only by a `use`, its viewBox mapped to the `use`'s
/// width and height.
#[test]
fn a_symbol_is_sized_by_its_use() {
    let drawing = read(&svg(
        "<symbol id='s' viewBox='0 0 10 10'><rect width='10' height='10'/></symbol>\
         <use href='#s' x='5' y='5' width='20' height='20'/>",
    ));
    let shapes = shapes(&drawing);
    assert_eq!(shapes.len(), 1);
    assert!(near(shapes[0].transform.apply((0.0, 0.0)), (5.0, 5.0)));
    assert!(near(shapes[0].transform.apply((10.0, 10.0)), (25.0, 25.0)));
}

// Styles.

/// Presentation attributes, then rules by specificity and order, then
/// the `style` attribute; `!important` above them; inherited properties
/// from the parent.
#[test]
fn the_cascade_orders_declarations() {
    let color = |style: &str, attributes: &str| {
        let (_, shape) = one(&format!(
            "<style>{style}</style><g fill='blue'><rect width='1' height='1' {attributes}/></g>"
        ));
        fill_color(&shape)
    };
    // Inherited.
    assert_eq!(color("", ""), Some(BLUE));
    assert_eq!(color("", "fill='red'"), Some(RED));
    // A rule over a presentation attribute, whatever its specificity.
    assert_eq!(color("rect{fill:green}", "fill='red'"), Some(GREEN));
    assert_eq!(color("*{fill:green}", "fill='red'"), Some(GREEN));
    // Specificity, then order.
    assert_eq!(
        color(
            "#a{fill:green} .b{fill:red} rect{fill:blue}",
            "id='a' class='b'"
        ),
        Some(GREEN)
    );
    assert_eq!(
        color(".b{fill:green} rect.b{fill:red}", "class='b'"),
        Some(RED)
    );
    assert_eq!(
        color(".b{fill:red} .b{fill:green}", "class='x b'"),
        Some(GREEN)
    );
    // `style` over rules, `!important` over `style`.
    assert_eq!(
        color("#a{fill:green}", "id='a' style='fill:red'"),
        Some(RED)
    );
    assert_eq!(
        color("#a{fill:green !important}", "id='a' style='fill:red'"),
        Some(GREEN)
    );
    assert_eq!(
        color(
            "#a{fill:green !important}",
            "id='a' style='fill:red !important'"
        ),
        Some(RED)
    );
    // A selector list: each part its own; an unsupported part matches
    // nothing, the others still apply.
    assert_eq!(color("g rect, .b{fill:green}", "class='b'"), Some(GREEN));
    assert_eq!(color("g rect{fill:green}", ""), Some(BLUE));
    assert_eq!(color("rect:hover{fill:green}", ""), Some(BLUE));
    assert_eq!(color("[fill]{fill:green}", ""), Some(BLUE));
    // At-rules are no rules here.
    assert_eq!(color("@media screen{rect{fill:green}}", ""), Some(BLUE));
}

/// `inherit` takes the parent's value; opacity is not inherited;
/// `currentColor` is the `color` property's, the caller's at the root.
#[test]
fn inheritance_and_current_color() {
    let (_, shape) = one(
        "<g fill='red' opacity='0.5'><g fill='blue'><rect width='1' height='1' \
         style='fill:inherit'/></g></g>",
    );
    assert_eq!(fill_color(&shape), Some(BLUE));
    // The group's opacity is its layer's, not the rect's.
    assert!(close(shape.opacity, 1.0));
    let (_, current) = one("<g color='red'><rect width='1' height='1' fill='currentColor'/></g>");
    assert_eq!(fill_color(&current), Some(RED));
    let drawing = parse(
        &svg("<rect width='1' height='1' fill='currentColor'/>"),
        &budget(),
        Options {
            color: GREEN,
            ..Options::default()
        },
    )
    .unwrap();
    assert_eq!(fill_color(&shapes(&drawing)[0]), Some(GREEN));
}

/// Inline, the root's `color` is the page's, `Options::color`, which
/// the page's cascade resolved: neither its `color` attribute, its
/// `style` nor its own sheet's rule re-resolve it, and a definition drawn
/// by reference agrees. An image's root's own `color` is its own.
#[test]
fn an_inline_roots_color_is_the_pages() {
    let markup = "<svg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 2 1' color='red' \
                  style='color:green'><style>svg{color:red !important}</style>\
                  <linearGradient id='g'><stop stop-color='currentColor'/>\
                  <stop offset='1' stop-color='currentColor'/></linearGradient>\
                  <rect width='1' height='1' fill='currentColor'/>\
                  <rect x='1' width='1' height='1' fill='url(#g)'/></svg>";
    let colors = |image: bool| {
        let options = Options {
            color: BLUE,
            image,
            ..Options::default()
        };
        let drawing = parse(markup, &budget(), options).unwrap();
        let shapes = shapes(&drawing);
        let (_, stops) = gradient_of(&drawing, &shapes[1]);
        (fill_color(&shapes[0]), stops[0].color)
    };
    assert_eq!(colors(false), (Some(BLUE), BLUE));
    assert_eq!(colors(true), (Some(RED), RED));
}

fn page_variables(style: &str) -> td_css::variables::CustomProperties {
    #[derive(Clone, Copy)]
    struct BoxRoot;
    impl td_css::selectors::Element for BoxRoot {
        fn tag_name(&self) -> &str {
            "svg"
        }
        fn attribute(&self, _: &str) -> Option<&str> {
            None
        }
        fn parent(&self) -> Option<Self> {
            None
        }
        fn previous_sibling(&self) -> Option<Self> {
            None
        }
        fn next_sibling(&self) -> Option<Self> {
            None
        }
        fn first_child(&self) -> Option<Self> {
            None
        }
        fn has_text(&self) -> bool {
            false
        }
        fn is_link(&self) -> bool {
            false
        }
    }
    td_css::StyleSet::new(&[])
        .unwrap()
        .compute(&BoxRoot, None, 16., style)
        .unwrap()
        .custom_properties()
        .unwrap()
}

#[test]
fn defined_tokens_spend_the_inline_readers_work() {
    let memory = budget();
    let markup = svg("<rect width='1' height='1' fill='var(--ink)'/>");
    let cost = |value: &str| {
        let vars = page_variables(&format!("--ink:{value}"));
        let (result, work) = parse_spent_with_properties(
            &markup,
            &memory,
            Options {
                image: false,
                ..Options::default()
            },
            Some(&vars),
        );
        result.unwrap();
        work
    };
    assert!(cost(&"x".repeat(1025)) >= cost("x") + 1024);
}

#[test]
fn standalone_paint_resolves_fallbacks_without_a_palette() {
    for style in [
        "",
        ":root {--: 1}",
        ":root {--bad:var(invalid)}",
        ":root {--a:blue}",
    ] {
        let markup = svg(&format!(
            "<style>{style}</style>\
            <rect width='2' height='2' fill='var(--none,blue)'/>\
            <rect width='1' height='1' fill='var(--none,color-mix(in srgb,red 50%,transparent))'/>"
        ));
        let drawing = parse(&markup, &budget(), Options::default()).unwrap();
        let rects = shapes(&drawing);
        assert_eq!(fill_color(&rects[0]), Some(BLUE), "{style}");
        assert_eq!(
            fill_color(&rects[1]),
            Some(Rgba { alpha: 128, ..RED }),
            "{style}"
        );
    }
}

#[test]
fn unchanged_quoted_servers_and_substituted_servers_are_distinct() {
    let markup = svg(r##"<style>:root {--empty:;}</style>
        <linearGradient id='g'><stop stop-color='blue'/><stop offset='1' stop-color='red'/></linearGradient>
        <g fill='red'>
        <rect width='3' height='3' fill='url("#g")'/>
        <rect width='3' height='3' fill='url("#g" var(--empty))'/>
        </g>"##);
    let drawing = parse(&markup, &budget(), Options::default()).unwrap();
    let rects = shapes(&drawing);
    let (_, stops) = gradient_of(&drawing, &rects[0]);
    assert_eq!(stops[0].color, BLUE);
    assert_eq!(fill_color(&rects[1]), Some(RED));
}

#[test]
fn root_palette_uses_local_priority_and_fallbacks_within_one_drawing() {
    let markup=svg("<style>:root {--a: blue!important;--b:var(--a);--bad:var(--bad)}\
                    @supports (color: red){:root {--a:red!important}}\
                    .red {fill:var(--bad,red)}</style>\
                    <style>:root {--a:red;--last:red;--last:blue}</style>\
                    <rect width='3' height='3' fill='var(--b)'/>\
                    <rect width='3' height='3' fill='var(--last)'/>\
                    <rect width='3' height='3' class='red'/>\
                    <rect width='3' height='3' fill='var(--none,color-mix(in srgb, var(--b) 50%, transparent))'/>");
    let (drawing, work) = parse_spent(&markup, &budget(), Options::default());
    let rects = shapes(&drawing.unwrap());
    assert_eq!(fill_color(&rects[0]), Some(BLUE));
    assert_eq!(fill_color(&rects[1]), Some(BLUE));
    assert_eq!(fill_color(&rects[2]), Some(RED));
    assert_eq!(fill_color(&rects[3]), Some(Rgba { alpha: 128, ..BLUE }));
    let options = Options {
        max_work: work - 1,
        ..Options::default()
    };
    assert!(
        matches!(parse_spent(&markup,&budget(),options),(Err(Error::Limit(Limit::Work)),n) if n==work-1)
    );
}

#[test]
fn only_inline_colors_can_use_the_pages_variable_context() {
    let memory = budget();
    let vars = page_variables("--text:red;--img:url(#g)");
    let markup = svg("<style>.a { stroke:var(--stroke,blue) }</style>\
            <linearGradient id='g'><stop stop-color='var(--start,blue)'/>\
            <stop offset='1' stop-color='red'/></linearGradient>\
            <g color='var(--text,blue)'>\
            <rect class='a' width='5' height='5' fill='var(--primary,currentColor)'/>\
            <rect width='1' height='1' fill='url(#g)'/>\
            <rect width='2' height='2' fill='red' style='fill:var(--img,blue)'/>\
            <rect width='1' height='1' fill='var(--gone,none)' stroke='blue'/>\
            </g>");
    let parse = |image, max_work| {
        parse_spent_with_properties(
            &markup,
            &memory,
            Options {
                image,
                max_work,
                ..Options::default()
            },
            Some(&vars),
        )
    };
    let (drawing, work) = parse(false, MAX_WORK);
    let drawing = drawing.unwrap();
    let rects = shapes(&drawing);
    assert_eq!(fill_color(&rects[0]), Some(RED));
    assert_eq!(rects[0].stroke.unwrap().paint, Paint::Color(BLUE));
    let (_, stops) = gradient_of(&drawing, &rects[1]);
    assert_eq!(stops[0].color, BLUE);
    assert_eq!(fill_color(&rects[2]), Some(RED));
    assert!(rects[3].fill.is_none());
    assert!(matches!(parse(false, work-1), (Err(Error::Limit(Limit::Work)), n) if n==work-1));
    let standalone = parse(true, MAX_WORK).0.unwrap();
    let rects = shapes(&standalone);
    assert_eq!(fill_color(&rects[0]), Some(BLUE));
    assert_eq!(rects[0].stroke.unwrap().paint, Paint::Color(BLUE));
    assert_eq!(fill_color(&rects[2]), Some(BLUE));
    assert!(rects[3].fill.is_none());
}

/// Inline into a box, the box is the root's viewport: a `100%` rect is
/// the box's 20 user units, not the root's own 10, which an image's
/// keeps, and a root of width 0 still draws.
#[test]
fn an_inline_roots_viewport_is_its_box() {
    let bounds = |size: &str, image: bool| {
        let markup = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' {size}>\
             <rect width='100%' height='100%'/></svg>"
        );
        let options = Options {
            image,
            object: Some((20.0, 20.0)),
            ..Options::default()
        };
        let drawing = parse(&markup, &budget(), options).unwrap();
        shapes(&drawing)
            .first()
            .map(|shape| (shape.bounds.width, shape.bounds.height))
    };
    assert_eq!(bounds("width='10' height='10'", false), Some((20.0, 20.0)));
    assert_eq!(bounds("width='10' height='10'", true), Some((10.0, 10.0)));
    assert_eq!(bounds("width='0' height='10'", false), Some((20.0, 20.0)));
}

/// Inline, the page decided the root's `display` and `visibility`: laid
/// and painted, it is drawn though its own `style` or sheet hides it. An
/// image's root hidden by its own is drawn empty.
#[test]
fn an_inline_roots_display_and_visibility_are_the_pages() {
    for hide in [
        "style='display:none'",
        "style='visibility:hidden'",
        "display='none'",
        "class='h'",
    ] {
        let markup = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 1 1' {hide}>\
             <style>.h{{display:none}}</style><rect width='1' height='1'/></svg>"
        );
        let drawn = |image: bool| {
            let options = Options {
                image,
                ..Options::default()
            };
            let drawing = parse(&markup, &budget(), options).unwrap();
            shapes(&drawing).iter().filter(|s| s.fill.is_some()).count()
        };
        assert_eq!((drawn(false), drawn(true)), (1, 0), "{hide}");
    }
}

// Gradients.

fn gradient_of(drawing: &Drawing, shape: &Shape) -> (Gradient, Vec<Stop>) {
    let Paint::Gradient(index) = shape.fill.unwrap().paint else {
        panic!("{:?}", shape.fill);
    };
    let gradient = *drawing.gradient(index).unwrap();
    (gradient, drawing.stops(gradient.stops).to_vec())
}

/// A linear gradient's geometry, units, transform and spread; its stops
/// ascending and clamped, their opacity in their color.
#[test]
fn a_linear_gradient_is_resolved() {
    let (drawing, shape) = one(
        "<linearGradient id='g' x1='10%' x2='0.9' y2='1' gradientTransform='scale(2)' \
         spreadMethod='reflect'>\
         <stop offset='0.5' stop-color='red'/>\
         <stop offset='20%' stop-color='blue' stop-opacity='0.5'/>\
         <stop offset='2' style='stop-color:green'/></linearGradient>\
         <rect width='1' height='1' fill='url(#g)'/>",
    );
    let (gradient, stops) = gradient_of(&drawing, &shape);
    assert_eq!(
        gradient.kind,
        GradientKind::Linear {
            x1: 0.1,
            y1: 0.0,
            x2: 0.9,
            y2: 1.0
        }
    );
    assert_eq!(gradient.units, Units::ObjectBoundingBox);
    assert_eq!(gradient.spread, Spread::Reflect);
    assert!(near(gradient.transform.apply((1.0, 1.0)), (2.0, 2.0)));
    let offsets: Vec<f32> = stops.iter().map(|s| s.offset).collect();
    assert_eq!(offsets, [0.5, 0.5, 1.0]);
    assert_eq!(stops[0].color, RED);
    assert_eq!(stops[1].color, Rgba { alpha: 128, ..BLUE });
    assert_eq!(stops[2].color, GREEN);
}

/// A stop's alpha rounds as f32::round does: 0.49999997 of alpha 1 is
/// the f32 just below a half, which an f32 `+ 0.5` would round up.
#[test]
fn a_stops_opacity_rounds_half_up_exactly() {
    let (drawing, shape) = one("<linearGradient id='g'>\
         <stop offset='0' stop-color='#00000001' stop-opacity='0.49999997'/>\
         <stop offset='1' stop-color='#00000001' stop-opacity='0.5'/></linearGradient>\
         <rect width='1' height='1' fill='url(#g)'/>");
    let (_, stops) = gradient_of(&drawing, &shape);
    let alphas: Vec<u8> = stops.iter().map(|s| s.color.alpha).collect();
    assert_eq!(alphas, [0, 1]);
}

/// An `href` chain lends attributes and stops a gradient lacks; user
/// space percentages are of the viewport; a radial gradient's focus is
/// its center unless given.
#[test]
fn a_gradient_takes_its_chains_attributes() {
    let (drawing, shape) = one(
        "<linearGradient id='base' gradientUnits='userSpaceOnUse' x1='50%' spreadMethod='repeat'>\
         <stop offset='0' stop-color='red'/><stop offset='1' stop-color='blue'/></linearGradient>\
         <radialGradient id='g' href='#base' cx='25%' r='10'/>\
         <rect width='1' height='1' fill='url(#g)'/>",
    );
    let (gradient, stops) = gradient_of(&drawing, &shape);
    assert_eq!(gradient.units, Units::UserSpaceOnUse);
    assert_eq!(gradient.spread, Spread::Repeat);
    assert_eq!(stops.len(), 2);
    // The linear one's `x1` names no radial attribute.
    let GradientKind::Radial {
        cx,
        cy,
        r,
        fx,
        fy,
        fr,
    } = gradient.kind
    else {
        panic!("{:?}", gradient.kind);
    };
    assert!(close(cx, 25.0) && close(cy, 50.0) && close(r, 10.0));
    assert!(close(fx, 25.0) && close(fy, 50.0) && close(fr, 0.0));
    // Object bounding box defaults.
    let (drawing, shape) = one(
        "<radialGradient id='g'><stop offset='0'/><stop offset='1' stop-color='red'/>\
         </radialGradient><rect width='1' height='1' fill='url(#g)'/>",
    );
    let (gradient, _) = gradient_of(&drawing, &shape);
    assert_eq!(
        gradient.kind,
        GradientKind::Radial {
            cx: 0.5,
            cy: 0.5,
            r: 0.5,
            fx: 0.5,
            fy: 0.5,
            fr: 0.0
        }
    );
    // One gradient used twice is read once.
    let twice = read(&svg(
        "<linearGradient id='g'><stop/><stop offset='1'/></linearGradient>\
         <rect width='1' height='1' fill='url(#g)'/><rect width='1' height='1' stroke='url(#g)'/>",
    ));
    assert!(twice.gradient(0).is_some() && twice.gradient(1).is_none());
}

/// One stop is its color; none paints nothing; a reference to no
/// gradient takes its fallback, else none.
#[test]
fn a_gradient_with_too_few_stops_or_none_at_all() {
    let (_, one_stop) = one(
        "<linearGradient id='g'><stop stop-color='red' stop-opacity='0'/></linearGradient>\
         <rect width='1' height='1' fill='url(#g)'/>",
    );
    assert_eq!(fill_color(&one_stop), Some(Rgba { alpha: 0, ..RED }));
    // A gradient of no stops is a paint server painting none, the
    // fallback unused.
    assert!(read(&svg(
        "<linearGradient id='g'/><rect width='1' height='1' fill='url(#g) red'/>"
    ))
    .ops()
    .is_empty());
    assert!(
        read(&svg("<rect width='1' height='1' fill='url(#missing)'/>"))
            .ops()
            .is_empty()
    );
    let (_, fallback) = one("<rect width='1' height='1' fill='url(#missing) red'/>");
    assert_eq!(fill_color(&fallback), Some(RED));
    let (_, not_gradient) = one("<rect id='other' width='1' height='1' fill='url(#other) blue'/>");
    assert_eq!(fill_color(&not_gradient), Some(BLUE));
}

// Clips.

fn clip_uses(drawing: &Drawing, shape: &Shape) -> Vec<ClipUse> {
    drawing.clip_uses(shape.clip).to_vec()
}

/// A `clip-path` reference is the shape's, its clip's shapes in the
/// referencing element's user space; one on a group its shapes', the
/// object bounding box then the group's.
#[test]
fn a_clip_path_reference_is_resolved() {
    let drawing = read(&svg(
        "<clipPath id='c' clip-rule='evenodd' transform='translate(1)'>\
         <rect width='5' height='5'/><circle r='2' clip-rule='nonzero'/>\
         <use href='#u' x='3'/><g><rect width='9' height='9'/></g></clipPath>\
         <defs><rect id='u' width='1' height='1'/></defs>\
         <rect width='10' height='10' clip-path='url(#c)' transform='translate(4)'/>",
    ));
    let shape = shapes(&drawing)[0];
    let uses = clip_uses(&drawing, &shape);
    assert_eq!(uses.len(), 1);
    assert!(near(uses[0].transform.apply((0.0, 0.0)), (4.0, 0.0)));
    let clip = drawing.clip(uses[0].clip).unwrap();
    assert_eq!(clip.units, Units::UserSpaceOnUse);
    assert!(near(clip.transform.apply((0.0, 0.0)), (1.0, 0.0)));
    let parts = drawing.clip_shapes(clip.shapes);
    // A group in a clip is not one of its shapes.
    assert_eq!(parts.len(), 3);
    assert_eq!(parts[0].rule, FillRule::EvenOdd);
    assert_eq!(parts[1].rule, FillRule::NonZero);
    assert!(near(parts[2].transform.apply((0.0, 0.0)), (3.0, 0.0)));
    let own = read(&svg(
        "<clipPath id='c' clipPathUnits='objectBoundingBox'><rect width='1' height='1'/></clipPath>\
         <rect x='2' width='10' height='4' clip-path='url(#c)'/>",
    ));
    let shape = shapes(&own)[0];
    assert_eq!(
        clip_uses(&own, &shape)[0].bounds,
        Rect {
            x: 2.0,
            y: 0.0,
            width: 10.0,
            height: 4.0
        }
    );
    // Naming no clipPath: unclipped.
    for reference in ["url(#missing)", "url(#r)", "none"] {
        let drawing = read(&svg(&format!(
            "<rect id='r' width='1' height='1' clip-path='{reference}'/>"
        )));
        assert_eq!(shapes(&drawing)[0].clip.len, 0, "{reference}");
    }
}

/// A group's object-bounding-box clip is of the group's bounding box:
/// all its geometry, a child that paints nothing or has its own clip
/// among it, in the group's user space.
#[test]
fn a_groups_clip_box_is_all_its_geometry() {
    let drawing = read(&svg(
        "<clipPath id='c' clipPathUnits='objectBoundingBox'><rect width='0.5' height='1'/></clipPath>\
         <clipPath id='d'><rect width='100' height='100'/></clipPath>\
         <g clip-path='url(#c)' transform='translate(5)'><rect width='10' height='10'/>\
         <rect x='20' width='10' height='5' clip-path='url(#d)'/>\
         <rect x='-7' y='-3' width='1' height='1' fill='none'/></g>",
    ));
    let both = shapes(&drawing);
    assert_eq!(both.len(), 2);
    let group_box = Rect {
        x: -7.0,
        y: -3.0,
        width: 37.0,
        height: 13.0,
    };
    for shape in &both {
        assert_eq!(clip_uses(&drawing, shape)[0].bounds, group_box);
    }
    // The second shape's own clip is inside the group's.
    let second = clip_uses(&drawing, &both[1]);
    assert_eq!(second.len(), 2);
    assert_eq!(
        drawing.clip(second[1].clip).unwrap().units,
        Units::UserSpaceOnUse
    );
}

/// Clips nest: a shape is drawn through each ancestor's and its own,
/// outermost first, at most `MAX_CLIP_NEST`; one that needs more is not
/// drawn, rather than drawn unclipped.
#[test]
fn clips_nest_to_their_bound() {
    let at = |depth: usize| {
        let mut body = String::new();
        for n in 0..depth {
            body.push_str(&format!(
                "<clipPath id='c{n}'><rect width='{}' height='9'/></clipPath>",
                n + 1
            ));
        }
        for n in 0..depth - 1 {
            body.push_str(&format!("<g clip-path='url(#c{n})'>"));
        }
        body.push_str(&format!(
            "<rect width='9' height='9' clip-path='url(#c{})'/>",
            depth - 1
        ));
        body.push_str(&"</g>".repeat(depth - 1));
        read(&svg(&body))
    };
    let drawing = at(MAX_CLIP_NEST);
    let uses = clip_uses(&drawing, &shapes(&drawing)[0]);
    let widths: Vec<f32> = uses
        .iter()
        .map(|u| {
            let clip = drawing.clip(u.clip).unwrap();
            let shape = drawing.clip_shapes(clip.shapes)[0];
            match drawing.segments(shape.path)[1] {
                Segment::Line((x, _)) => x,
                other => panic!("{other:?}"),
            }
        })
        .collect();
    assert_eq!(widths, [1.0, 2.0, 3.0, 4.0]);
    assert!(shapes(&at(MAX_CLIP_NEST + 1)).is_empty());
    // A group's clip inside viewports, each turned from the one before,
    // that fill the chain.
    let turned = |clipped: &str| {
        svg(&format!(
            "<clipPath id='c'><rect width='5' height='5'/></clipPath>{}{clipped}{}",
            "<svg width='50' transform='rotate(1)'>".repeat(MAX_CLIP_NEST),
            "</svg>".repeat(MAX_CLIP_NEST)
        ))
    };
    assert!(shapes(&read(&turned(
        "<g clip-path='url(#c)'><rect width='9' height='9'/></g>"
    )))
    .is_empty());
    assert_eq!(
        shapes(&read(&turned("<rect width='9' height='9'/>"))).len(),
        1
    );
    // One more turned viewport is one clip too many.
    assert!(shapes(&read(&turned(
        "<svg width='50' transform='rotate(1)'><rect width='9' height='9'/></svg>"
    )))
    .is_empty());
}

/// Properties a clip's shapes inherit come from where the `clipPath` is
/// defined, and a hidden ancestor hides them.
#[test]
fn a_clip_inherits_from_where_it_is_defined() {
    let rule = |markup: &str| {
        let drawing = read(markup);
        let shape = shapes(&drawing)[0];
        let clip = drawing.clip(clip_uses(&drawing, &shape)[0].clip).unwrap();
        drawing
            .clip_shapes(clip.shapes)
            .iter()
            .map(|s| s.rule)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        rule(
            "<svg xmlns='http://www.w3.org/2000/svg' clip-rule='evenodd'>\
             <defs><clipPath id='c'><rect width='5' height='5'/></clipPath></defs>\
             <rect width='9' height='9' clip-path='url(#c)'/></svg>"
        ),
        [FillRule::EvenOdd]
    );
    assert_eq!(
        rule(
            "<svg xmlns='http://www.w3.org/2000/svg'>\
             <g visibility='hidden' display='none'><clipPath id='c'><rect width='5' height='5'/>\
             <rect width='1' height='1' visibility='visible'/></clipPath></g>\
             <rect width='9' height='9' clip-path='url(#c)'/></svg>"
        ),
        [FillRule::NonZero]
    );
}

/// The clip work a drawing asks of its rasterizer is bounded: over every
/// span of clip uses written, the segments of each clip in it, exactly to
/// `MAX_CLIP_WORK`.
#[test]
fn the_clip_work_is_bounded() {
    // A clip of 64 segments: a move, 62 lines and a close.
    let clip = format!(
        "<clipPath id='c'><path d='M0 0{} Z'/></clipPath>",
        " L1 1".repeat(62)
    );
    // Each rect's own bounds make its span its own.
    let at = |count: usize| {
        let rects: String = (0..count)
            .map(|n| format!("<rect x='{n}' width='1' height='1' clip-path='url(#c)'/>"))
            .collect();
        svg(&format!("{clip}{rects}"))
    };
    let count = MAX_CLIP_WORK / 64;
    assert_eq!(shapes(&read(&at(count))).len(), count);
    assert_eq!(limited(&at(count + 1)), Limit::ClipWork);
}

/// Shapes drawn through one group clip share its span, and its mask: a
/// group clip of 2000 segments over 200 shapes is one mask, not 200.
#[test]
fn a_group_clip_is_one_mask() {
    let markup = svg(&format!(
        "<clipPath id='c'><path d='M0 0{}'/></clipPath><g clip-path='url(#c)'>{}</g>",
        " L1 1".repeat(1999),
        "<rect width='1' height='1'/>".repeat(200)
    ));
    let drawing = read(&markup);
    let drawn = shapes(&drawing);
    assert_eq!(drawn.len(), 200);
    assert!(drawn.iter().all(|shape| shape.clip == drawn[0].clip));
}

// Layers.

fn push_bounds(op: &Op) -> Rect {
    match op {
        Op::Push { bounds, .. } => *bounds,
        other => panic!("{other:?}"),
    }
}

/// Group opacity is a layer, at most `MAX_LAYERS` deep, deeper folded
/// into the shapes; an empty layer is none; a shape with a fill and a
/// stroke under opacity is a layer of its own.
#[test]
fn group_opacity_is_a_layer() {
    let rect = "<rect width='1' height='1'/>";
    let drawing = read(&svg(&format!(
        "<g opacity='0.5'><g opacity='0.5'><g opacity='0.5'>{rect}</g></g></g>"
    )));
    let ops = drawing.ops();
    assert_eq!(ops.len(), 5);
    assert!(matches!(ops[0], Op::Push { opacity, .. } if opacity == 0.5));
    assert!(matches!(ops[1], Op::Push { opacity, .. } if opacity == 0.5));
    let Op::Shape(shape) = ops[2] else {
        panic!("{ops:?}");
    };
    assert!(close(shape.opacity, 0.5));
    assert_eq!((ops[3], ops[4]), (Op::Pop, Op::Pop));
    assert!(read(&svg("<g opacity='0.5'><g/></g>")).ops().is_empty());
    let both = read(&svg(
        "<rect width='1' height='1' stroke='red' opacity='0.5'/>",
    ));
    assert_eq!(both.ops().len(), 3);
    assert!(matches!(both.ops()[0], Op::Push { opacity, .. } if opacity == 0.5));
}

/// A layer's bounds hold what is drawn in it, strokes included, in the
/// root's user space.
#[test]
fn a_layer_is_bounded_by_its_content() {
    let drawing = read(&svg("<g opacity='0.5' transform='translate(100 0)'>\
         <rect x='10' y='10' width='5' height='5' stroke='red' stroke-width='2' \
         stroke-linejoin='round'/><rect x='30' y='0' width='1' height='1'/></g>"));
    assert_eq!(
        push_bounds(&drawing.ops()[0]),
        Rect {
            x: 109.0,
            y: 0.0,
            width: 22.0,
            height: 16.0
        }
    );
    // A miter reaches its limit past the half width.
    let miter = read(&svg(
        "<g opacity='0.5'><rect x='10' y='10' width='5' height='5' stroke='red' \
         stroke-width='2'/></g>",
    ));
    assert_eq!(
        push_bounds(&miter.ops()[0]),
        Rect {
            x: 6.0,
            y: 6.0,
            width: 13.0,
            height: 13.0
        }
    );
}

// The viewport and the intrinsic size.

/// Absolute width and height; the ratio from them, else the viewBox.
#[test]
fn the_intrinsic_size() {
    let intrinsic = |attributes: &str| {
        read(&format!(
            "<svg {attributes}><rect width='1' height='1'/></svg>"
        ))
        .intrinsic()
    };
    assert_eq!(
        intrinsic("width='20' height='10px' viewBox='0 0 1 1'"),
        Intrinsic {
            width: Some(20.0),
            height: Some(10.0),
            ratio: Some((20.0, 10.0))
        }
    );
    assert_eq!(
        intrinsic("width='1in' viewBox='0 0 4 3'"),
        Intrinsic {
            width: Some(96.0),
            height: None,
            ratio: Some((4.0, 3.0))
        }
    );
    assert_eq!(
        intrinsic("width='100%' height='50%' viewBox='0 0 2 1'"),
        Intrinsic {
            width: None,
            height: None,
            ratio: Some((2.0, 1.0))
        }
    );
    assert_eq!(
        intrinsic(""),
        Intrinsic {
            width: None,
            height: None,
            ratio: None
        }
    );
    // A viewBox of no width is none, and draws nothing.
    let disabled = read("<svg viewBox='0 0 0 5'><rect width='1' height='1'/></svg>");
    assert_eq!(disabled.viewport().view_box, None);
    assert!(disabled.ops().is_empty());
    assert_eq!(
        read("<svg viewBox='0,1 2 , 3' preserveAspectRatio='xMinYMax slice'/>").viewport(),
        Viewport {
            width: None,
            height: None,
            view_box: Some(Rect {
                x: 0.0,
                y: 1.0,
                width: 2.0,
                height: 3.0
            }),
            aspect: AspectRatio {
                align: Some((Align::Min, Align::Max)),
                slice: true
            }
        }
    );
    assert_eq!(refused("<p>no picture</p>"), Error::NotSvg);
}

/// With no viewBox and no size, percentages are of 300 by 150.
#[test]
fn percentages_default_to_300_by_150() {
    let drawing = read("<svg><rect width='50%' height='50%'/></svg>");
    let bounds = shapes(&drawing)[0].bounds;
    assert!(
        close(bounds.width, 150.0) && close(bounds.height, 75.0),
        "{bounds:?}"
    );
}

/// The map a consumer draws the root by: its viewBox fitted to the box.
#[test]
fn the_root_fits_its_box() {
    let drawing = read("<svg viewBox='0 0 10 10'/>");
    let fit = drawing.fit(40.0, 20.0).unwrap();
    assert!(near(fit.apply((0.0, 0.0)), (10.0, 0.0)));
    assert!(near(fit.apply((10.0, 10.0)), (30.0, 20.0)));
    assert_eq!(read("<svg/>").fit(5.0, 5.0), Some(Transform::IDENTITY));
    assert_eq!(drawing.fit(0.0, 5.0), None);
    assert_eq!(
        read("<svg viewBox='0 0 1e-40 1e-40'/>").fit(100.0, 100.0),
        None
    );
}

/// Read as an image, a root with no viewBox fits as one of its width and
/// height, each missing one the default object size's (300 by 150), so
/// at another size it is scaled, not drawn at its own in the corner;
/// one with a viewBox fits as it would inline. Inline, it is the
/// identity.
#[test]
fn an_image_with_no_view_box_fits_its_own_size() {
    let image = |markup: &str| {
        let options = Options {
            image: true,
            ..Options::default()
        };
        parse(markup, &budget(), options).unwrap()
    };
    let sized = "<svg width='24' height='12'/>";
    let fit = image(sized).fit(48.0, 24.0).unwrap();
    assert!(near(fit.apply((24.0, 12.0)), (48.0, 24.0)));
    // Kept its ratio, centred: 24 by 12 in a 48-pixel square.
    let fit = image(sized).fit(48.0, 48.0).unwrap();
    assert!(near(fit.apply((0.0, 0.0)), (0.0, 12.0)));
    assert!(near(fit.apply((24.0, 12.0)), (48.0, 36.0)));
    assert_eq!(read(sized).fit(48.0, 24.0), Some(Transform::IDENTITY));
    // No height: 150; neither: 300 by 150; a percentage is none.
    let fit = image("<svg width='60'/>").fit(120.0, 300.0).unwrap();
    assert!(near(fit.apply((60.0, 150.0)), (120.0, 300.0)));
    for markup in ["<svg/>", "<svg width='50%' height='10%'/>"] {
        let fit = image(markup).fit(600.0, 300.0).unwrap();
        assert!(near(fit.apply((300.0, 150.0)), (600.0, 300.0)), "{markup}");
    }
    // A zero size draws nothing, whatever the box.
    for markup in ["<svg width='0' height='10'/>", "<svg height='0'/>"] {
        assert_eq!(image(markup).fit(10.0, 10.0), None, "{markup}");
    }
    // Its own viewBox rules.
    let fit = image("<svg width='24' height='12' viewBox='0 0 2 1'/>")
        .fit(48.0, 24.0)
        .unwrap();
    assert!(near(fit.apply((2.0, 1.0)), (48.0, 24.0)));
    assert_eq!(DEFAULT_OBJECT_SIZE, (300.0, 150.0));
}

/// With no viewBox, a root's percentages are of its own width and
/// height, each missing one the default object size's: one axis given,
/// the other 300 or 150, as an image's synthesized viewBox has them.
#[test]
fn a_roots_percentages_take_each_missing_size_from_the_default() {
    let centre = |markup: &str| {
        let drawing = read(markup);
        let shape = shapes(&drawing)[0];
        let (mut x, mut y) = (0.0f32, 0.0f32);
        for (px, py) in drawing.segments(shape.path).iter().filter_map(end) {
            (x, y) = (x.max(px), y.max(py));
        }
        (x, y)
    };
    // A 1-px square at (50%, 50%): its far corner one past the centre.
    let square = "<rect x='50%' y='50%' width='1' height='1'/>";
    let got = centre(&format!("<svg width='60'>{square}</svg>"));
    assert!(near(got, (31.0, 76.0)), "{got:?}");
    let got = centre(&format!("<svg height='40'>{square}</svg>"));
    assert!(near(got, (151.0, 21.0)), "{got:?}");
    let got = centre(&format!("<svg>{square}</svg>"));
    assert!(near(got, (151.0, 76.0)), "{got:?}");
}

/// Read as an image into a box (`Options::object`), a root with no
/// viewBox is fitted as engines draw an SVG image: as if its viewBox
/// were each side's absolute size, else that share of the box's, else
/// the box's, stretched to the box whatever its `preserveAspectRatio`;
/// its percentages are of that viewBox. A root with a viewBox keeps its
/// own `preserveAspectRatio`. A box side not finite or negative is the
/// default object size's; a zero one draws nothing.
#[test]
fn an_image_in_a_box_is_fitted_as_engines_draw_it() {
    let image = |markup: &str, object: (f32, f32)| {
        let options = Options {
            image: true,
            object: Some(object),
            ..Options::default()
        };
        parse(markup, &budget(), options).unwrap()
    };
    // Half the box wide: its 200 by 100 stretched across the 400.
    let drawing = image(
        "<svg width='50%' preserveAspectRatio='xMinYMin'>\
         <circle cx='50' cy='50' r='50'/><rect width='50%' height='50%'/></svg>",
        (400.0, 100.0),
    );
    let fit = drawing.fit(400.0, 100.0).unwrap();
    assert!(near(fit.apply((0.0, 0.0)), (0.0, 0.0)));
    assert!(near(fit.apply((100.0, 50.0)), (200.0, 50.0)));
    assert!(near(fit.apply((200.0, 100.0)), (400.0, 100.0)));
    let bounds = shapes(&drawing)[1].bounds;
    assert!(
        close(bounds.width, 100.0) && close(bounds.height, 50.0),
        "{bounds:?}"
    );
    // Both given, in a box of another ratio: the whole box, not
    // letterboxed.
    let fit = image("<svg width='60' height='30'/>", (100.0, 100.0))
        .fit(100.0, 100.0)
        .unwrap();
    assert!(near(fit.apply((0.0, 0.0)), (0.0, 0.0)));
    assert!(near(fit.apply((60.0, 30.0)), (100.0, 100.0)));
    // One given: its 60 and the box's 100 stretched to the box; its
    // percentages of them.
    let drawing = image(
        "<svg width='60'><rect x='50%' y='50%' width='1' height='1'/></svg>",
        (400.0, 100.0),
    );
    let corner = drawing
        .segments(shapes(&drawing)[0].path)
        .iter()
        .filter_map(end)
        .fold((0.0f32, 0.0f32), |(x, y), (px, py)| (x.max(px), y.max(py)));
    assert!(near(corner, (31.0, 51.0)), "{corner:?}");
    let fit = drawing.fit(400.0, 100.0).unwrap();
    assert!(near(fit.apply((0.0, 0.0)), (0.0, 0.0)));
    assert!(near(fit.apply((60.0, 100.0)), (400.0, 100.0)));
    // A negative share is in error: the box's.
    let fit = image("<svg width='-50%'/>", (400.0, 100.0))
        .fit(400.0, 100.0)
        .unwrap();
    assert!(near(fit.apply((400.0, 100.0)), (400.0, 100.0)));
    // Its own viewBox keeps its own preserveAspectRatio.
    let fit = image("<svg width='50%' viewBox='0 0 10 10'/>", (400.0, 100.0))
        .fit(400.0, 100.0)
        .unwrap();
    assert!(near(fit.apply((0.0, 0.0)), (150.0, 0.0)));
    assert!(near(fit.apply((10.0, 10.0)), (250.0, 100.0)));
    // With no box, as before: the default's, by its own ratio.
    let options = Options {
        image: true,
        ..Options::default()
    };
    let unboxed = parse("<svg width='60' height='30'/>", &budget(), options).unwrap();
    let fit = unboxed.fit(100.0, 100.0).unwrap();
    assert!(near(fit.apply((0.0, 0.0)), (0.0, 25.0)));
    // A box past the values' invariant is held within it, so it still
    // fits.
    assert!(image("<svg/>", (f32::MAX, 100.0))
        .fit(400.0, 100.0)
        .is_some());
    // Stretched on both axes, an unclamped box's map would collapse.
    assert!(image("<svg/>", (f32::MAX, f32::MAX))
        .fit(400.0, 100.0)
        .is_some());
    // A side no box has is the default's; a zero one is kept, and draws
    // nothing.
    for object in [(f32::NAN, -1.0), (f32::INFINITY, -0.5)] {
        let drawing = image("<svg><rect width='50%' height='50%'/></svg>", object);
        let bounds = shapes(&drawing)[0].bounds;
        assert!(
            close(bounds.width, 150.0) && close(bounds.height, 75.0),
            "{object:?} {bounds:?}"
        );
    }
    assert_eq!(image("<svg/>", (0.0, 100.0)).fit(10.0, 100.0), None);
    assert_eq!(image("<svg/>", (100.0, 0.0)).fit(100.0, 10.0), None);
}

/// Drawn into a box, an image's `<style media>` is evaluated against the
/// box whatever its root's size or viewBox, as engines size its view to
/// the box; with none, against its own size.
#[test]
fn an_images_media_queries_are_of_its_box() {
    let image = |root: &str, object: Option<(f32, f32)>| {
        let options = Options {
            image: true,
            object,
            ..Options::default()
        };
        let markup = format!(
            "<svg {root}><style media='(min-width:350px) and (max-width:450px)'>\
             rect{{display:none}}</style><rect width='1' height='1'/></svg>"
        );
        parse(&markup, &budget(), options).unwrap().ops().len()
    };
    for root in [
        "",
        "viewBox='0 0 4 1'",
        "width='24' height='24'",
        "width='24'",
    ] {
        assert_eq!(image(root, Some((400.0, 100.0))), 0, "{root}");
        assert_eq!(image(root, Some((200.0, 100.0))), 1, "{root}");
    }
    assert_eq!(image("width='400' height='24'", None), 0);
    assert_eq!(image("width='24' height='24'", None), 1);
}

/// A nested `svg` or used `symbol` of no size, or a zero viewBox, draws
/// nothing; a negative size is in error and ignored; its content is
/// clipped to its viewport.
#[test]
fn a_viewport_of_no_size_draws_nothing() {
    let rect = "<rect width='1' height='1'/>";
    for nothing in [
        format!("<svg width='0'>{rect}</svg>"),
        format!("<svg viewBox='0 0 0 10'>{rect}</svg>"),
        format!("<symbol id='s'>{rect}</symbol><use href='#s' width='0'/>"),
        format!("<symbol id='s' height='0'>{rect}</symbol><use href='#s'/>"),
    ] {
        assert!(read(&svg(&nothing)).ops().is_empty(), "{nothing}");
    }
    // A negative width on the use: the symbol's own, else 100%.
    let negative = read(&svg(
        "<symbol id='s' viewBox='0 0 10 10'><rect width='10' height='10'/></symbol>\
         <use href='#s' width='-5' height='-5'/>",
    ));
    let shape = shapes(&negative)[0];
    assert!(near(shape.transform.apply((10.0, 10.0)), (100.0, 100.0)));
    let nested = read(&svg(
        "<svg x='5' y='6' width='20' height='10' viewBox='0 0 2 1'><rect width='9' height='9'/></svg>",
    ));
    let shape = shapes(&nested)[0];
    let uses = clip_uses(&nested, &shape);
    assert_eq!(uses.len(), 1);
    assert_eq!(
        uses[0].bounds,
        Rect {
            x: 5.0,
            y: 6.0,
            width: 20.0,
            height: 10.0
        }
    );
    let clip = nested.clip(uses[0].clip).unwrap();
    assert_eq!(clip.units, Units::ObjectBoundingBox);
    assert_eq!(uses[0].transform, Transform::IDENTITY);
}

/// A gradient or clip with percentages is read for each viewport it is
/// drawn in.
#[test]
fn definitions_are_read_per_viewport() {
    let drawing = read(&svg(
        "<linearGradient id='g' gradientUnits='userSpaceOnUse' x2='100%'>\
         <stop/><stop offset='1'/></linearGradient>\
         <clipPath id='c'><rect width='50%' height='50%'/></clipPath>\
         <rect width='1' height='1' fill='url(#g)' clip-path='url(#c)'/>\
         <svg viewBox='0 0 10 10'><rect width='1' height='1' fill='url(#g)' clip-path='url(#c)'/></svg>",
    ));
    let x2 = |index: u32| match drawing.gradient(index).unwrap().kind {
        GradientKind::Linear { x2, .. } => x2,
        other => panic!("{other:?}"),
    };
    assert_eq!((x2(0), x2(1)), (100.0, 10.0));
    let all = shapes(&drawing);
    let width = |shape: &Shape| {
        let uses = clip_uses(&drawing, shape);
        let clip = drawing.clip(uses.last().unwrap().clip).unwrap();
        let path = drawing.clip_shapes(clip.shapes)[0].path;
        match drawing.segments(path)[1] {
            Segment::Line((x, _)) => x,
            other => panic!("{other:?}"),
        }
    };
    assert_eq!((width(&all[0]), width(&all[1])), (50.0, 5.0));
}

// Inert.

/// Nothing outside the document is named: an external `href`, a URL
/// other than `#id`, `@import`, `<image>`, `<script>`, an event
/// attribute or `<foreignObject>` adds nothing to the drawing.
#[test]
fn references_outside_the_document_are_inert() {
    let base = "<rect id='r' width='10' height='10' fill='red'/>\
                <linearGradient id='base'><stop/><stop offset='1'/></linearGradient>";
    let plain = dump(&read(&svg(base)));
    for extra in [
        "<image href='https://example.org/a.png' width='10' height='10'/>",
        "<image xlink:href='data:image/png;base64,AAAA' width='10' height='10'/>",
        "<script href='https://example.org/a.js'>fetch('https://example.org')</script>",
        "<foreignObject width='10' height='10'><img src='https://example.org/a.png'/>\
         <iframe src='https://example.org'></iframe></foreignObject>",
        "<use href='https://example.org/a.svg#r'/>",
        "<use xlink:href='other.svg#r'/>",
        "<use href='data:image/svg+xml,%3Csvg/%3E#r'/>",
        "<use xml:href='#r'/><use xmlns:href='#r'/>",
        "<style>@import url(https://example.org/a.css); @import 'b.css';</style>",
        "<style>@font-face{src:url(https://example.org/f.woff)}</style>",
        "<style type='text/plain'>rect{fill:blue}</style>",
        "<linearGradient id='far' href='https://example.org/a.svg#base'/>\
         <rect width='1' height='1' fill='url(#far)'/>",
        "<a href='https://example.org'></a>",
        "<set attributeName='fill' to='blue'/>",
    ] {
        let drawing = read(&svg(&format!("{base}{extra}")));
        assert_eq!(dump(&drawing), plain, "{extra}");
    }
    let events = read(&format!(
        "<svg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 100 100' onload='go()'>\
         <rect id='r' width='10' height='10' fill='red' onclick='go()' onmouseover='go()'/>\
         {}</svg>",
        "<linearGradient id='base'><stop/><stop offset='1'/></linearGradient>"
    ));
    assert_eq!(dump(&events), plain);
    // A paint or clip by any other URL is none, or its fallback, even
    // where the document has an element of the fragment's id.
    let (_, fallback) = one(
        "<linearGradient id='g'><stop/><stop offset='1'/></linearGradient>\
         <rect width='1' height='1' fill='url(https://example.org/#g) blue'/>",
    );
    assert_eq!(fill_color(&fallback), Some(BLUE));
    assert!(read(&svg(
        "<rect width='1' height='1' fill='url(https://example.org/g.svg#r)'/>"
    ))
    .ops()
    .is_empty());
    let (_, unclipped) = one("<clipPath id='c'><rect width='1' height='1'/></clipPath>\
         <rect width='1' height='1' style='clip-path:url(https://example.org/#c)'/>");
    assert_eq!(unclipped.clip.len, 0);
}

/// An `id` is exact; an `href` loses the spaces about it, as a URL does.
#[test]
fn ids_are_exact_and_hrefs_trimmed() {
    let drawn = |body: &str| shapes(&read(&svg(body))).len();
    assert_eq!(
        drawn("<defs><rect id='r ' width='1' height='1'/></defs><use href='#r'/>"),
        0
    );
    assert_eq!(
        drawn("<defs><rect id='r' width='1' height='1'/></defs><use href=' #r\t'/>"),
        1
    );
}

/// td-svg's own closure: the parser, td-css's syntax and td-alloc, and
/// nothing that fetches or resolves a URL.
#[test]
fn nothing_it_depends_on_fetches() {
    let manifest = include_str!("../Cargo.toml");
    let dependencies = manifest.split("[dependencies]").nth(1).unwrap();
    let names: Vec<&str> = dependencies
        .lines()
        .filter(|line| line.contains("path"))
        .map(|line| line.split_whitespace().next().unwrap())
        .collect();
    assert_eq!(names, ["td-alloc", "td-css", "td-html", "td-math"]);
    assert!(!manifest.contains("dev-dependencies"));
    let lock = include_str!("../Cargo.lock");
    assert_eq!(lock.matches("[[package]]").count(), 6);
    for name in [
        "td-fetch-client",
        "td-url",
        "td-net",
        "td-page",
        "td-web",
        "td-mail",
    ] {
        assert!(!lock.contains(&format!("\"{name}\"")), "{name}");
    }
}

// Finite values.

/// Every f32 a drawing holds, through its accessors.
fn values(drawing: &Drawing) -> Vec<f32> {
    let mut out = Vec::new();
    let viewport = drawing.viewport();
    out.extend(viewport.width);
    out.extend(viewport.height);
    let rect = |r: Rect, out: &mut Vec<f32>| out.extend([r.x, r.y, r.width, r.height]);
    let transform = |t: Transform, out: &mut Vec<f32>| out.extend([t.a, t.b, t.c, t.d, t.e, t.f]);
    let segments = |span: Span, out: &mut Vec<f32>| {
        for segment in drawing.segments(span) {
            match *segment {
                Segment::Move(p) | Segment::Line(p) => out.extend([p.0, p.1]),
                Segment::Quad(c, p) => out.extend([c.0, c.1, p.0, p.1]),
                Segment::Cubic(a, b, p) => out.extend([a.0, a.1, b.0, b.1, p.0, p.1]),
                Segment::Close => {}
            }
        }
    };
    if let Some(v) = viewport.view_box {
        rect(v, &mut out);
    }
    for op in drawing.ops() {
        match op {
            Op::Shape(shape) => {
                segments(shape.path, &mut out);
                transform(shape.transform, &mut out);
                rect(shape.bounds, &mut out);
                out.push(shape.opacity);
                if let Some(fill) = shape.fill {
                    out.push(fill.opacity);
                }
                if let Some(stroke) = shape.stroke {
                    out.extend([stroke.width, stroke.miter_limit, stroke.dash_offset]);
                    out.push(stroke.opacity);
                    out.extend(drawing.dashes(stroke.dashes));
                }
                for clip_use in drawing.clip_uses(shape.clip) {
                    transform(clip_use.transform, &mut out);
                    rect(clip_use.bounds, &mut out);
                }
            }
            Op::Push { opacity, bounds } => {
                out.push(*opacity);
                rect(*bounds, &mut out);
            }
            Op::Pop => {}
        }
    }
    let mut index = 0;
    while let Some(gradient) = drawing.gradient(index) {
        match gradient.kind {
            GradientKind::Linear { x1, y1, x2, y2 } => out.extend([x1, y1, x2, y2]),
            GradientKind::Radial {
                cx,
                cy,
                r,
                fx,
                fy,
                fr,
            } => out.extend([cx, cy, r, fx, fy, fr]),
        }
        transform(gradient.transform, &mut out);
        out.extend(drawing.stops(gradient.stops).iter().map(|s| s.offset));
        index += 1;
    }
    let mut index = 0;
    while let Some(clip) = drawing.clip(index) {
        transform(clip.transform, &mut out);
        for shape in drawing.clip_shapes(clip.shapes) {
            transform(shape.transform, &mut out);
            segments(shape.path, &mut out);
        }
        index += 1;
    }
    out
}

fn bounded(drawing: &Drawing) -> bool {
    values(drawing)
        .iter()
        .all(|v| v.is_finite() && v.abs() <= MAX_VALUE)
}

/// Out-of-range geometry is clamped or dropped: what a drawing holds is
/// finite and within `MAX_VALUE`.
#[test]
fn extreme_geometry_stays_finite() {
    // Corrected radii past the clamp: the arc is a line.
    assert_eq!(
        d("M-4e8-4e8 A 1 1 0 0 1 4e8 4e8"),
        [Segment::Move((-4e8, -4e8)), Segment::Line((4e8, 4e8))]
    );
    for body in [
        "<path d='M0 0 A 1e9 1e-140 0 0 1 1e9 1' stroke='red'/>",
        "<path d='M-1e9 0 A 1e300 1 0 1 1 1e9 1'/>",
        "<g transform='scale(1e9)'><g transform='scale(1e9)'><g transform='scale(1e9)'>\
         <g transform='scale(1e9)'><g transform='scale(1e9)'><g transform='scale(1e9)'>\
         <rect width='1' height='1'/></g></g></g></g></g></g>",
        "<svg viewBox='0 0 1e-40 1e-40'><rect width='1' height='1'/></svg>",
        "<g transform='scale(0)'><rect width='1' height='1'/></g>",
        "<svg viewBox='0 0 1e30 1e30'><rect width='100%' height='100%' stroke='red' stroke-width='100%'/></svg>",
        "<g opacity='0.5' transform='matrix(1e9 0 0 1e9 0 0)'><rect width='1e9' height='1e9'/></g>",
    ] {
        let drawing = read(&svg(body));
        assert!(bounded(&drawing), "{body}: {:?}", values(&drawing));
    }
    // Every point is within half of `MAX_VALUE`, so a size is within it.
    let (drawing, _) = one("<rect x='4e8' y='4e8' width='4e8' height='4e8'/>");
    let half = MAX_VALUE / 2.0;
    assert!(
        values(&drawing).iter().all(|v| v.abs() <= half),
        "{:?}",
        values(&drawing)
    );
    // The pen stays where a drawing may hold it: back from past the clamp.
    assert_eq!(
        d("M0 0 l5e8 0 l5e8 0 l-3e8 0"),
        [
            Segment::Move((0.0, 0.0)),
            Segment::Line((half, 0.0)),
            Segment::Line((half, 0.0)),
            Segment::Line((2e8, 0.0))
        ]
    );
    let far = d(&format!("M0 0{}", " l1e9 1e9".repeat(1000)));
    assert!(far
        .iter()
        .filter_map(end)
        .all(|(x, y)| x <= MAX_VALUE / 2.0 && y <= MAX_VALUE / 2.0));
    // Six scales of 1e9 are past what a transform holds: not drawn.
    assert!(read(&svg(
        "<g transform='scale(1e9) scale(1e9)'><rect width='1' height='1'/></g>"
    ))
    .ops()
    .is_empty());
    // A number past the clamp is clamped where it is read.
    assert_eq!(
        read("<svg viewBox='0 0 1e300 1e300'/>").viewport().view_box,
        Some(Rect {
            x: 0.0,
            y: 0.0,
            width: MAX_VALUE / 2.0,
            height: MAX_VALUE / 2.0
        })
    );
}

/// Documents of random extreme values: every drawing is bounded.
#[test]
fn fuzzed_drawings_stay_finite() {
    let numbers = [
        "0",
        "1",
        "-1",
        "1e9",
        "-1e9",
        "1e38",
        "-3e38",
        "1e300",
        "1e-40",
        "1e-300",
        "5e8",
        "-5e8",
        "0.5",
        "1e39",
        "123456789012",
    ];
    let mut seed = 0x2545_f491_4f6c_dd1du64;
    let mut next = |n: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed % n as u64) as usize
    };
    for _ in 0..300 {
        let mut pick = || numbers[next(numbers.len())];
        let (a, b, c, e, f, g, h, i) = (
            pick(),
            pick(),
            pick(),
            pick(),
            pick(),
            pick(),
            pick(),
            pick(),
        );
        let body = format!(
            "<linearGradient id='l' x1='{a}' x2='{b}%' gradientTransform='scale({c})'>\
             <stop/><stop offset='1'/></linearGradient>\
             <radialGradient id='r' r='{e}' fr='{f}' cx='{g}%'><stop/><stop offset='1'/></radialGradient>\
             <clipPath id='c' clipPathUnits='objectBoundingBox' transform='scale({h})'>\
             <circle r='{i}'/></clipPath>\
             <g transform='matrix({a} {b} {c} {e} {f} {g})' opacity='0.5' clip-path='url(#c)'>\
             <path d='M{a} {b} A{c} {e} {f} 0 1 {g} {h} l{i} {a} q{b} {c} {e} {f} z' \
             fill='url(#l)' stroke='url(#r)' stroke-width='{h}%' stroke-dasharray='{i} {a}'/>\
             <svg x='{b}' width='{c}' height='{e}' viewBox='0 0 {f} {g}'>\
             <rect width='{h}%' height='{i}' rx='{a}' fill='url(#r)'/></svg>\
             <ellipse rx='{b}%' ry='{c}' transform='rotate({e}) skewX({f})'/></g>"
        );
        let drawing = read(&svg(&body));
        assert!(bounded(&drawing), "{body}: {:?}", values(&drawing));
    }
}

// Paint servers.

/// An object-bounding-box gradient on a box of no width or height is in
/// error: the fallback, else none.
#[test]
fn a_gradient_on_a_flat_box_takes_its_fallback() {
    let gradient = "<linearGradient id='g'><stop/><stop offset='1'/></linearGradient>\
                    <linearGradient id='u' gradientUnits='userSpaceOnUse'><stop/>\
                    <stop offset='1'/></linearGradient>";
    let (_, shape) = one(&format!("{gradient}<line x2='10' stroke='url(#g) lime'/>"));
    assert_eq!(
        shape.stroke.unwrap().paint,
        Paint::Color(Rgba {
            red: 0,
            green: 255,
            blue: 0,
            alpha: 255
        })
    );
    let (_, none) = one(&format!("{gradient}<line x2='10' stroke='url(#g)'/>"));
    assert!(none.stroke.is_none());
    let (_, user) = one(&format!("{gradient}<line x2='10' stroke='url(#u) lime'/>"));
    assert!(matches!(user.stroke.unwrap().paint, Paint::Gradient(_)));
}

/// A stop inherits from where its gradient is defined.
#[test]
fn a_stop_inherits_from_its_gradient() {
    let (drawing, shape) = one(
        "<g color='red'><linearGradient id='g'><stop stop-color='currentColor'/>\
         <stop offset='1' stop-color='blue'/></linearGradient></g>\
         <rect width='1' height='1' fill='url(#g)'/>",
    );
    let (_, stops) = gradient_of(&drawing, &shape);
    assert_eq!(stops[0].color, RED);
}

/// A gradient's chain is broken at a loop or past `MAX_GRADIENT_CHAIN`
/// links, and paints with what it collected, as browsers do.
#[test]
fn a_gradients_chain_is_bounded() {
    let at = |length: usize, fallback: &str| {
        let mut body =
            String::from("<linearGradient id='g0'><stop/><stop offset='1'/></linearGradient>");
        for n in 1..length {
            body.push_str(&format!("<linearGradient id='g{n}' href='#g{}'/>", n - 1));
        }
        read(&svg(&format!(
            "{body}<rect width='1' height='1' fill='url(#g{}){fallback}'/>",
            length - 1
        )))
    };
    let drawing = at(MAX_GRADIENT_CHAIN, "");
    assert_eq!(drawing.stops(drawing.gradient(0).unwrap().stops).len(), 2);
    // One link further, the stops are not reached: the chain is in
    // error, its fallback else none. Five links is one too many.
    assert_eq!(fill_color(&shapes(&at(5, " blue"))[0]), Some(BLUE));
    assert!(at(5, "").ops().is_empty());
    // A chain that ends without stops paints none, fallback or not.
    let (_, ended) = one("<linearGradient id='g' href='#h'/><linearGradient id='h'/>\
         <rect width='1' height='1' fill='url(#g) blue' stroke='red'/>");
    assert!(ended.fill.is_none());
    // A loop collects each link once, the stops among them.
    let (drawing, cycle) = one("<linearGradient id='g' href='#h' x1='0.5'/>\
         <linearGradient id='h' href='#g' x2='0.25'><stop stop-color='red'/>\
         <stop offset='1'/></linearGradient>\
         <rect width='1' height='1' fill='url(#g) blue'/>");
    let (gradient, stops) = gradient_of(&drawing, &cycle);
    assert_eq!(stops.len(), 2);
    assert_eq!(
        gradient.kind,
        GradientKind::Linear {
            x1: 0.5,
            y1: 0.0,
            x2: 0.25,
            y2: 0.0
        }
    );
    // A loop without stops is cut by the bound: the fallback.
    let (_, alone) =
        one("<linearGradient id='g' href='#g'/><rect width='1' height='1' fill='url(#g) blue'/>");
    assert_eq!(fill_color(&alone), Some(BLUE));
}

/// A radial gradient's focal radius is at most its radius; a gradient of
/// no extent paints its last stop's color.
#[test]
fn degenerate_gradients_are_normalized() {
    let (drawing, shape) = one(
        "<radialGradient id='g' r='0.25' fr='0.5'><stop/><stop offset='1'/></radialGradient>\
         <rect width='1' height='1' fill='url(#g)'/>",
    );
    let (gradient, _) = gradient_of(&drawing, &shape);
    assert!(matches!(gradient.kind, GradientKind::Radial { r, fr, .. } if r == 0.25 && fr == 0.25));
    for degenerate in [
        "<linearGradient id='g' x1='0.5' x2='0.5'><stop/><stop offset='1' stop-color='red'/></linearGradient>",
        "<radialGradient id='g' r='0'><stop/><stop offset='1' stop-color='red'/></radialGradient>",
    ] {
        let (_, shape) = one(&format!(
            "{degenerate}<rect width='1' height='1' fill='url(#g)'/>"
        ));
        assert_eq!(fill_color(&shape), Some(RED), "{degenerate}");
    }
}

// Styles.

/// `initial`, `unset` and `inherit`, in an attribute or a declaration.
#[test]
fn the_css_wide_keywords() {
    let color = |inner: &str| fill_color(&one(&format!("<g fill='red'>{inner}</g>")).1);
    assert_eq!(
        color("<rect width='1' height='1' fill='initial'/>"),
        Some(Rgba::BLACK)
    );
    assert_eq!(
        color("<rect width='1' height='1' fill='blue' style='fill:unset'/>"),
        Some(RED)
    );
    assert_eq!(
        color("<rect width='1' height='1' fill='blue' style='fill:inherit'/>"),
        Some(RED)
    );
    // Unset on a property not inherited is its initial value.
    let (_, shape) = one(
        "<g opacity='0.5'><rect width='1' height='1' opacity='0.25' style='opacity:unset'/></g>",
    );
    assert!(close(shape.opacity, 1.0));
}

/// An invalid value is ignored, whatever the property.
#[test]
fn an_invalid_display_is_ignored() {
    assert!(read(&svg(
        "<rect width='1' height='1' display='none' style='display:bogus'/>"
    ))
    .ops()
    .is_empty());
    assert_eq!(
        shapes(&read(&svg(
            "<rect width='1' height='1' display='none' style='display:inline'/>"
        )))
        .len(),
        1
    );
}

/// `<style media>` is evaluated against the environment given, else a
/// light screen of the drawing's intrinsic size; a `type` other than CSS
/// is no sheet.
#[test]
fn a_style_elements_media_and_type() {
    let color = |style: &str, options: Options| {
        let drawing = parse(
            &svg(&format!("{style}<rect width='1' height='1'/>")),
            &budget(),
            options,
        )
        .unwrap();
        fill_color(&shapes(&drawing)[0])
    };
    let plain = Options::default();
    assert_eq!(
        color("<style media='screen'>rect{fill:red}</style>", plain),
        Some(RED)
    );
    assert_eq!(
        color("<style media='print'>rect{fill:red}</style>", plain),
        Some(Rgba::BLACK)
    );
    // The viewBox is 100 wide.
    let wide = "<style media='(min-width: 500px)'>rect{fill:red}</style>";
    assert_eq!(color(wide, plain), Some(Rgba::BLACK));
    let environment = Environment {
        width: 1000.0,
        ..Environment::default()
    };
    let given = Options {
        environment: Some(environment),
        ..plain
    };
    assert_eq!(color(wide, given), Some(RED));
    // One side given, no viewBox: that side, the other the default's.
    let sized = |root: &str, media: &str| {
        let markup = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' {root}><style media='{media}'>\
             rect{{fill:red}}</style><rect width='1' height='1'/></svg>"
        );
        fill_color(&shapes(&parse(&markup, &budget(), plain).unwrap())[0])
    };
    assert_eq!(sized("width='600'", "(min-width: 500px)"), Some(RED));
    assert_eq!(
        sized("width='600'", "(min-height: 151px)"),
        Some(Rgba::BLACK)
    );
    assert_eq!(sized("height='400'", "(min-height: 300px)"), Some(RED));
    assert_eq!(
        sized("height='400'", "(min-width: 301px)"),
        Some(Rgba::BLACK)
    );
    assert_eq!(
        color("<style media='((('>rect{fill:red}</style>", plain),
        Some(Rgba::BLACK)
    );
    assert_eq!(
        color("<style type='text/plain'>rect{fill:red}</style>", plain),
        Some(Rgba::BLACK)
    );
    assert_eq!(
        color("<style type=' TEXT/CSS '>rect{fill:red}</style>", plain),
        Some(RED)
    );
}

// Geometry.

/// A closed subpath of no length stays, for a cap to draw as a dot.
#[test]
fn a_zero_length_subpath_is_kept() {
    let (drawing, shape) = one("<path d='M5 5 Z' stroke='red' stroke-linecap='round'/>");
    assert_eq!(
        drawing.segments(shape.path),
        [Segment::Move((5.0, 5.0)), Segment::Close]
    );
    assert_eq!(
        shape.bounds,
        Rect {
            x: 5.0,
            y: 5.0,
            width: 0.0,
            height: 0.0
        }
    );
}

/// The grammar's commas: none before a command, none trailing an
/// argument list; `1.` is no number.
#[test]
fn commas_and_points_follow_the_grammar() {
    use Segment::*;
    assert_eq!(d("M0 0 L1 1, L2 2"), [Move((0.0, 0.0)), Line((1.0, 1.0))]);
    assert_eq!(d("M0 0 L1 1 L 1. 2"), [Move((0.0, 0.0)), Line((1.0, 1.0))]);
    assert_eq!(d("M0 0 L .5.5"), [Move((0.0, 0.0)), Line((0.5, 0.5))]);
    for bad in ["translate(1,)", "scale(2),", "Translate(10)", "SCALE(2)"] {
        assert_eq!(
            transform_of(&format!("<rect width='1' height='1' transform='{bad}'/>")),
            Transform::IDENTITY,
            "{bad}"
        );
    }
    assert_eq!(
        transform_of("<rect width='1' height='1' transform='translate(1), scale(2)'/>")
            .apply((1.0, 0.0)),
        (3.0, 0.0)
    );
}

/// Radii too small to reach the end are scaled up to just reach it: a
/// half turn of the circle through both ends.
#[test]
fn an_arcs_radii_are_corrected() {
    let half = d("M 0 0 A 1 1 0 0 1 10 0");
    assert_eq!(half.len(), 3, "{half:?}");
    let middle = end(&half[1]).unwrap();
    assert!(near(middle, (5.0, -5.0)), "{middle:?}");
}

// The tree.

/// A `switch` draws its first child that is drawn here and names no
/// condition.
#[test]
fn a_switch_skips_conditions_and_what_it_cannot_draw() {
    let drawing = read(&svg(
        "<switch><foreignObject requiredExtensions='http://ns.adobe.com/AdobeIllustrator/10.0/'/>\
         <text>no</text><g systemLanguage='en'><rect width='1' height='1'/></g>\
         <g><rect width='2' height='2'/></g><rect width='3' height='3'/></switch>",
    ));
    let all = shapes(&drawing);
    assert_eq!(all.len(), 1);
    assert!(close(all[0].bounds.width, 2.0));
}

/// HTML's tree builder ends the SVG at an HTML element outside an
/// integration point, and an HTML element left open inside one keeps
/// what follows: DESIGN.md §8 states these.
#[test]
fn html_breakouts_lose_what_follows() {
    let rect = "<rect width='1' height='1'/>";
    for breakout in [
        "<metadata><meta/></metadata>",
        "<g><p/></g>",
        "<g><font color='red'/></g>",
        "<foreignObject><div/></foreignObject>",
        "<title><tspan/></title>",
    ] {
        assert!(
            read(&svg(&format!("{breakout}{rect}"))).ops().is_empty(),
            "{breakout}"
        );
    }
    assert_eq!(
        shapes(&read(&svg(&format!("<desc><b>x</b></desc>{rect}")))).len(),
        1
    );
}

// Bounds.

fn limited(markup: &str) -> Limit {
    match refused(markup) {
        Error::Limit(limit) => limit,
        other => panic!("{other:?}"),
    }
}

fn work(markup: &str) -> u64 {
    read(markup).work()
}

/// td-html's steps parsing `markup`, each a unit of td-svg's work.
fn steps(markup: &str) -> u64 {
    let limits = td_html::html5::ParseLimits::default();
    let (parsed, steps) = td_html::document::parse_spent(markup, limits, &budget());
    assert!(parsed.is_ok());
    steps as u64
}

/// td-svg's own work reading `markup`, less td-html's steps.
fn own(markup: &str) -> u64 {
    work(markup) - steps(markup)
}

#[test]
fn the_input_is_bounded() {
    let open = "<svg><!--";
    let shut = "--></svg>";
    let at = |len: usize| format!("{open}{}{shut}", "x".repeat(len - open.len() - shut.len()));
    assert_eq!(at(MAX_INPUT).len(), MAX_INPUT);
    read(&at(MAX_INPUT));
    assert_eq!(limited(&at(MAX_INPUT + 1)), Limit::Input);
}

#[test]
fn the_nodes_are_bounded() {
    // The document, html, head, body and svg, then the groups.
    let at = |groups: usize| format!("<svg>{}</svg>", "<g/>".repeat(groups));
    read(&at(MAX_NODES - 5));
    assert_eq!(limited(&at(MAX_NODES - 4)), Limit::Nodes);
}

#[test]
fn the_depth_is_bounded() {
    let at = |levels: usize| {
        format!(
            "<svg>{}<rect width='1' height='1'/>{}</svg>",
            "<g>".repeat(levels),
            "</g>".repeat(levels)
        )
    };
    // The root, 62 groups and the rect: 64 deep.
    assert_eq!(shapes(&read(&at(MAX_DEPTH - 2))).len(), 1);
    assert_eq!(limited(&at(MAX_DEPTH - 1)), Limit::Depth);
}

#[test]
fn the_elements_visited_are_bounded() {
    // The root and defs, then 151 uses each visiting itself, its group
    // and the group's 432: 2 + 151 × 434 = 65536.
    let at = |extra: usize| {
        format!(
            "<svg><defs><g id='a'>{}</g></defs>{}{}</svg>",
            "<g/>".repeat(432),
            "<use href='#a'/>".repeat(151),
            "<g/>".repeat(extra)
        )
    };
    read(&at(0));
    assert_eq!(limited(&at(1)), Limit::Elements);
}

/// `MAX_OPS` counts every op, the pops a layer owes among them.
#[test]
fn the_ops_are_bounded() {
    let at = |count: usize| svg(&"<line x2='1' stroke='red'/>".repeat(count));
    assert_eq!(read(&at(MAX_OPS)).ops().len(), MAX_OPS);
    assert_eq!(limited(&at(MAX_OPS + 1)), Limit::Ops);
    let layered = |count: usize| {
        svg(&format!(
            "<g opacity='0.5'>{}</g>",
            "<line x2='1' stroke='red'/>".repeat(count)
        ))
    };
    assert_eq!(read(&layered(MAX_OPS - 2)).ops().len(), MAX_OPS);
    assert_eq!(limited(&layered(MAX_OPS - 1)), Limit::Ops);
}

/// `MAX_SEGMENTS` counts the segments drawn, a span drawn twice twice,
/// and those a drawing holds.
#[test]
fn the_segments_are_bounded() {
    let path = format!("<path id='p' d='M0 0{}'/>", " L1 1".repeat(65_535));
    let at = |extra: &str| {
        svg(&format!(
            "<defs>{path}</defs>{}{extra}",
            "<use href='#p'/>".repeat(MAX_SEGMENTS / 65_536)
        ))
    };
    assert_eq!(shapes(&read(&at(""))).len(), MAX_SEGMENTS / 65_536);
    assert_eq!(limited(&at("<path d='M0 0 L1 1'/>")), Limit::Segments);
    let held = |count: usize| {
        svg(&format!(
            "<path d='M0 0{}' fill='none'/>",
            "h1".repeat(count - 1)
        ))
    };
    assert!(read(&held(MAX_SEGMENTS)).ops().is_empty());
    let clipped = |count: usize| {
        svg(&format!(
            "<clipPath id='c' clipPathUnits='objectBoundingBox'><rect width='1' height='1'/></clipPath>\
             <g clip-path='url(#c)'><path d='M0 0{}' fill='none'/></g>",
            "h1".repeat(count - 1)
        ))
    };
    // The clip's rect holds five: the path's read for the group's box
    // fills the rest.
    assert!(read(&clipped(MAX_SEGMENTS - 5)).ops().is_empty());
    assert_eq!(limited(&clipped(MAX_SEGMENTS - 4)), Limit::Segments);
}

/// A `use` of itself or an ancestor is skipped alone; a branch past
/// `MAX_USE_DEPTH`, which a cycle meets, is not drawn.
#[test]
fn use_nesting_is_bounded() {
    let at = |uses: usize| {
        let mut defs = String::from("<rect id='u0' width='1' height='1'/>");
        for n in 1..uses {
            defs.push_str(&format!("<use id='u{n}' href='#u{}'/>", n - 1));
        }
        svg(&format!(
            "<defs>{defs}</defs><use href='#u{}'/><circle r='1'/>",
            uses - 1
        ))
    };
    assert_eq!(shapes(&read(&at(MAX_USE_DEPTH))).len(), 2);
    assert_eq!(shapes(&read(&at(MAX_USE_DEPTH + 1))).len(), 1);
    let drawn = |body: &str| shapes(&read(&svg(body))).len();
    assert_eq!(drawn("<use id='me' href='#me'/><circle r='1'/>"), 1);
    assert_eq!(
        drawn("<g id='up'><rect width='1' height='1'/><use href='#up'/></g>"),
        1
    );
    // A `use` of an element holding a `use` it is drawn within (SVG 2's
    // shadow-including ancestors) is skipped alone.
    assert_eq!(
        drawn(
            "<defs><g id='a'><rect width='1' height='1'/><use href='#b'/></g>\
             <g id='b'><use href='#a'/></g></defs><use href='#a'/>"
        ),
        1
    );
    assert_eq!(
        drawn(
            "<g id='a'><rect width='1' height='1'/><use href='#b'/></g>\
             <g id='b'><rect width='2' height='2'/><use href='#a'/></g>"
        ),
        4
    );
}

/// Billion laughs by `use`: ten of the last level each level, as deep as
/// `MAX_USE_DEPTH` allows, refused at its bound with little work.
#[test]
fn a_use_bomb_is_refused() {
    let bomb = |leaf: &str| {
        let mut defs = format!("<g id='l0'>{leaf}</g>");
        for n in 1..MAX_USE_DEPTH {
            defs.push_str(&format!(
                "<g id='l{n}'>{}</g>",
                format!("<use href='#l{}'/>", n - 1).repeat(10)
            ));
        }
        svg(&format!(
            "<defs>{defs}</defs><use href='#l{}'/>",
            MAX_USE_DEPTH - 1
        ))
    };
    let tight = Options {
        max_work: 3_000_000,
        ..Options::default()
    };
    let limit = |leaf: &str| match parse(&bomb(leaf), &budget(), tight) {
        Err(Error::Limit(limit)) => limit,
        other => panic!("{:?}", other.map(|d| d.work())),
    };
    // A leaf whose markup costs a thousand units to read, read once.
    let leaf = format!("<line x2='1' style='{}'/>", "stroke:red;".repeat(100));
    assert_eq!(limit(&leaf), Limit::Ops);
    assert_eq!(limit("<g/>"), Limit::Elements);
}

/// Reading is bounded by its work: `Options::max_work` at the work a
/// document takes reads it, one less refuses it; by default the bound is
/// `MAX_WORK`.
#[test]
fn reading_is_bounded_by_work() {
    let markup = svg(&format!(
        "<style>.a{{fill:red}}</style><defs><path id='p' d='M0 0 L5 5 Q 1 2 3 4'/></defs>{}",
        "<use href='#p' class='a'/>".repeat(50)
    ));
    let needed = work(&markup);
    let at = |max_work: u64| {
        parse(
            &markup,
            &budget(),
            Options {
                max_work,
                ..Options::default()
            },
        )
    };
    assert_eq!(at(needed).unwrap().work(), needed);
    assert_eq!(at(needed - 1).err(), Some(Error::Limit(Limit::Work)));
    // 4096 rules every element matches, over 30000 elements.
    let heavy = svg(&format!(
        "<style>{}</style>{}",
        "*{fill:red}".repeat(MAX_SELECTORS),
        "<g/>".repeat(30_000)
    ));
    assert_eq!(limited(&heavy), Limit::Work);
}

/// `parse_spent` gives the work reading spent, read or refused: a
/// drawing's own, what was charged before another refusal, at which
/// `max_work` that refusal is still met and one less meets
/// `Limit::Work`, and all of `max_work` for that.
#[test]
fn a_refusal_reports_the_work_it_spent() {
    let at = |markup: &str, max_work: u64| {
        let options = Options {
            max_work,
            ..Options::default()
        };
        parse_spent(markup, &budget(), options)
    };
    let drawn = svg("<rect width='1' height='1'/>");
    let (read, spent) = at(&drawn, MAX_WORK);
    assert_eq!(read.unwrap().work(), spent);
    // Refused near its start, and refused after drawing.
    let not_svg = format!("<html><p>{}</p></html>", "x".repeat(4000));
    let ops = svg(&"<rect width='1' height='1'/>".repeat(MAX_OPS + 1));
    for (markup, error) in [
        (not_svg.as_str(), Error::NotSvg),
        (ops.as_str(), Error::Limit(Limit::Ops)),
    ] {
        let (read, spent) = at(markup, MAX_WORK);
        assert_eq!(read.err(), Some(error));
        assert!(spent >= markup.len() as u64 && spent < MAX_WORK, "{spent}");
        assert_eq!(at(markup, spent).0.err(), Some(error));
        assert_eq!(
            at(markup, spent - 1).0.err(),
            Some(Error::Limit(Limit::Work))
        );
    }
    assert!(at(&ops, MAX_WORK).1 > at(&not_svg, MAX_WORK).1 * 10);
    // Refused by td-html for its depth, and for the work lent it.
    let deep = svg(&"<g>".repeat(MAX_DEPTH + 16));
    let (read, spent) = at(&deep, MAX_WORK);
    assert_eq!(read.err(), Some(Error::Limit(Limit::Depth)));
    assert_eq!(at(&deep, spent).0.err(), Some(Error::Limit(Limit::Depth)));
    assert_eq!(
        at(&deep, spent - 1).0.err(),
        Some(Error::Limit(Limit::Work))
    );
    let (read, spent) = at(&deep, deep.len() as u64 + 10);
    assert_eq!(read.err(), Some(Error::Limit(Limit::Work)));
    assert_eq!(spent, deep.len() as u64 + 10);
    let (read, spent) = at(&ops, 1000);
    assert_eq!(read.err(), Some(Error::Limit(Limit::Work)));
    assert_eq!(spent, 1000);
    // Refused before any is charged.
    let long = "x".repeat(MAX_INPUT + 1);
    let (read, spent) = at(&long, MAX_WORK);
    assert_eq!(read.err(), Some(Error::Limit(Limit::Input)));
    assert_eq!(spent, 0);
}

/// td-html's steps are td-svg's work: a document's work is its own and
/// theirs, so one whose tokens cost far more than its bytes, many short
/// attributes a tag compared with each other, is bounded by them.
#[test]
fn the_parsers_steps_are_work() {
    let small = svg("<rect width='1' height='1'/>");
    assert_eq!(work(&small), own(&small) + steps(&small));
    assert!(steps(&small) >= small.len() as u64);
    let tag: String = (0..255).map(|n| format!(" a{n}")).collect();
    let short = svg(&format!("<x{tag}/>").repeat(32));
    let parsed = steps(&short);
    assert!(parsed > 20 * short.len() as u64, "{parsed}");
    assert!(work(&short) > parsed);
    let options = Options {
        max_work: parsed,
        ..Options::default()
    };
    assert_eq!(
        parse(&short, &budget(), options).err(),
        Some(Error::Limit(Limit::Work))
    );
}

/// Drawing a node again reads nothing of its markup again: another use
/// of a path costs the same however long its data and style.
#[test]
fn a_use_revisit_reads_nothing_again() {
    let cost = |segments: usize, declarations: usize, uses: usize| {
        work(&svg(&format!(
            "<defs><path id='p' d='M0 0{}' style='{}' transform='{}'/></defs>{}",
            " L1 1".repeat(segments),
            "fill:red;".repeat(declarations),
            "scale(1) ".repeat(declarations),
            "<use href='#p'/>".repeat(uses)
        )))
    };
    let small = cost(10, 10, 2) - cost(10, 10, 1);
    let large = cost(5000, 5000, 2) - cost(5000, 5000, 1);
    // The markup grew by one use either way.
    assert_eq!(small, large);
    assert!(small < 200, "{small}");
}

/// A rule matched by several selectors applies once.
#[test]
fn a_rule_matched_twice_applies_once() {
    let rule = "fill:red;fill-opacity:1;fill-rule:nonzero;stroke:none;stroke-width:1;\
                stroke-opacity:1;stroke-linejoin:miter;stroke-linecap:butt;stroke-miterlimit:4;\
                stroke-dasharray:none;stroke-dashoffset:0;color:red;visibility:visible;\
                clip-rule:nonzero;opacity:1;display:inline;stop-color:red;stop-opacity:1;\
                clip-path:none";
    let cost = |selectors: &str| {
        work(&svg(&format!(
            "<style>{selectors}{{{rule}}}</style>{}",
            "<rect class='a' width='1' height='1'/>".repeat(1000)
        )))
    };
    let once = cost(".a");
    let thrice = cost(".a,rect,*");
    // Two more selectors tried per element, not the rule's 20
    // declarations twice more.
    assert!(thrice - once < 30_000, "{once} {thrice}");
}

/// A shape that paints nothing reads no geometry.
#[test]
fn a_shape_that_paints_nothing_reads_no_geometry() {
    let cost = |segments: usize| {
        let data = " L1 1".repeat(segments);
        let markup = svg(&format!("<path fill='none' d='M0 0{data}'/>"));
        (own(&markup), markup.len() as u64)
    };
    let (small, small_len) = cost(10);
    let (large, large_len) = cost(20_000);
    assert_eq!(large - small, large_len - small_len);
}

/// A gradient read once is read once whatever it resolved to.
#[test]
fn a_one_stop_gradient_is_read_once() {
    let cost = |fill: &str, uses: usize| {
        work(&svg(&format!(
            "<linearGradient id='g'><stop stop-color='red'/></linearGradient>{}",
            format!("<rect width='1' height='1' fill='{fill}'/>").repeat(uses)
        )))
    };
    // Fills of one length and one token: the markup costs the same, and
    // each rect's reference costs its lookups, not a read: the id's
    // search among one, two steps of its byte and one more, and one
    // probe of the index.
    let gradient = cost("url(#g)", 3) - cost("url(#g)", 2);
    let plain = cost("#ff0000", 3) - cost("#ff0000", 2);
    assert_eq!(cost("url(#g)", 4) - cost("url(#g)", 3), gradient);
    assert_eq!(gradient - plain, 2 * 2 + 1, "{gradient} {plain}");
}

fn gradients(count: usize) -> String {
    let mut body = String::new();
    for n in 0..count {
        body.push_str(&format!(
            "<linearGradient id='g{n}'><stop/><stop offset='1'/></linearGradient>\
             <rect width='1' height='1' fill='url(#g{n})'/>"
        ));
    }
    svg(&body)
}

#[test]
fn the_gradients_are_bounded() {
    assert!(read(&gradients(MAX_GRADIENTS))
        .gradient(MAX_GRADIENTS as u32 - 1)
        .is_some());
    assert_eq!(limited(&gradients(MAX_GRADIENTS + 1)), Limit::Gradients);
}

#[test]
fn a_gradients_stops_are_bounded() {
    let at = |count: usize| {
        svg(&format!(
            "<linearGradient id='g'>{}</linearGradient><rect width='1' height='1' fill='url(#g)'/>",
            "<stop/>".repeat(count)
        ))
    };
    let drawing = read(&at(MAX_STOPS));
    assert_eq!(
        drawing.stops(drawing.gradient(0).unwrap().stops).len(),
        MAX_STOPS
    );
    assert_eq!(limited(&at(MAX_STOPS + 1)), Limit::Stops);
}

#[test]
fn the_clips_are_bounded() {
    let at = |count: usize| {
        let mut body = String::new();
        for n in 0..count {
            body.push_str(&format!(
                "<clipPath id='c{n}'><rect width='1' height='1'/></clipPath>\
                 <rect width='1' height='1' clip-path='url(#c{n})'/>"
            ));
        }
        svg(&body)
    };
    assert!(read(&at(MAX_CLIPS)).clip(MAX_CLIPS as u32 - 1).is_some());
    assert_eq!(limited(&at(MAX_CLIPS + 1)), Limit::Clips);
}

/// Past `MAX_DASHES` values a dash array is invalid, and ignored as a
/// negative one is; an odd count is repeated after the bound is met.
#[test]
fn a_dash_array_is_bounded() {
    let dashes = |count: usize| {
        let (drawing, shape) = one(&format!(
            "<path d='M0 0 H 1' stroke='red' stroke-dasharray='{}'/>",
            vec!["1"; count].join(" ")
        ));
        drawing.dashes(shape.stroke.unwrap().dashes).len()
    };
    assert_eq!(dashes(MAX_DASHES), MAX_DASHES);
    assert_eq!(dashes(MAX_DASHES - 1), 2 * (MAX_DASHES - 1));
    assert_eq!(dashes(MAX_DASHES + 1), 0);
    // Ignored, it leaves an earlier value standing, and the inherited one.
    let (drawing, shape) = one(&format!(
        "<path d='M0 0 H 1' stroke='red' stroke-dasharray='1 2' style='stroke-dasharray:{}'/>",
        vec!["1"; MAX_DASHES + 1].join(" ")
    ));
    assert_eq!(drawing.dashes(shape.stroke.unwrap().dashes), [1.0, 2.0]);
    let (drawing, shape) = one(&format!(
        "<g stroke-dasharray='3'><path d='M0 0 H 1' stroke='red' stroke-dasharray='{}'/></g>",
        vec!["1"; MAX_DASHES + 1].join(" ")
    ));
    assert_eq!(drawing.dashes(shape.stroke.unwrap().dashes), [3.0, 3.0]);
}

#[test]
fn the_selectors_are_bounded() {
    let at = |count: usize| {
        let rules: Vec<String> = (0..count).map(|n| format!(".c{n}")).collect();
        svg(&format!("<style>{}{{fill:red}}</style>", rules.join(",")))
    };
    read(&at(MAX_SELECTORS));
    assert_eq!(limited(&at(MAX_SELECTORS + 1)), Limit::Selectors);
}

// Charge.

/// The drawing holds its charge in the budget it was read in, and gives
/// it back as it drops; reading held nothing past its return.
#[test]
fn the_charge_is_returned_on_drop() {
    let memory = budget();
    let before = memory.used();
    let drawing = parse(&gradients(8), &memory, Options::default()).unwrap();
    let held = memory.used();
    assert!(held > before);
    let again = parse(&gradients(8), &memory, Options::default()).unwrap();
    assert_eq!(memory.used() - held, held - before);
    drop(again);
    drop(drawing);
    assert_eq!(memory.used(), before);
}

/// A budget without the room refuses for memory, whatever it is short
/// of, and holds nothing after.
#[test]
fn a_budget_without_the_room_refuses() {
    let markup = gradients(8);
    let mut refusals = 0;
    for limit in (0..128).map(|n| 2048 * (n + 1)) {
        let memory = Budget::with_reservation_limit(limit, usize::MAX).unwrap();
        let fresh = memory.used();
        match parse(&markup, &memory, Options::default()) {
            Err(Error::Memory) => refusals += 1,
            Err(other) => panic!("{limit}: {other:?}"),
            Ok(_) => {}
        }
        assert_eq!(memory.used(), fresh, "{limit}");
    }
    assert!(refusals > 0);
}

#[test]
fn every_drawing_reservation_belongs_to_the_caller() {
    let markup = svg(
        "<style media='screen and (min-width: 1px)'>path{fill:url(#g)}</style>\
        <defs><linearGradient id='g'><stop stop-color='red'/><stop offset='1' stop-color='blue'/></linearGradient>\
         <clipPath id='c' clipPathUnits='objectBoundingBox'><rect width='1' height='1'/></clipPath></defs>\
         <g opacity='0.5' clip-path='url(#c)'><path d='M0 0 L9 0 L9 9 Z' style='stroke:black;stroke-dasharray:2 1'/></g>",
    );
    let reference = read(&markup);
    assert_eq!(
        reference.stops(reference.gradient(0).unwrap().stops).len(),
        2
    );
    assert!(reference.clip(0).is_some());
    assert!(matches!(reference.ops().first(), Some(Op::Push { .. })));
    let shape = shapes(&reference)[0];
    assert_eq!(reference.dashes(shape.stroke.unwrap().dashes), [2.0, 1.0]);
    assert!(!reference.clip_uses(shape.clip).is_empty());
    let expected = dump(&reference);
    let parent = budget();
    let baseline = parent.used();
    for attempts in 0..1024 {
        let term = parent
            .child_with_reservation_limit(parent.limit(), attempts)
            .unwrap();
        let parsed = parse(&markup, &term, Options::default());
        let success = match parsed {
            Ok(drawing) => {
                assert!(attempts > 0);
                assert!(term.used() > Budget::metadata_bytes());
                assert_eq!(dump(&drawing), expected);
                true
            }
            Err(Error::Memory) => false,
            Err(error) => panic!("attempt {attempts}: {error:?}"),
        };
        assert_eq!(term.used(), Budget::metadata_bytes());
        drop(term);
        assert_eq!(parent.used(), baseline);
        if success {
            return;
        }
    }
    panic!("drawing exhausted the reservation sweep");
}

// Work: every attribute read is charged, once.

/// `defs` with `PAD` replaced by `pad`, and `uses` drawn in `visits`
/// viewports of their own: what reading it costs.
fn charged(defs: &str, uses: &str, pad: &str, visits: usize) -> u64 {
    let body: String = (1..=visits)
        .map(|k| format!("<svg width='{k}' height='{k}'>{uses}</svg>"))
        .collect();
    work(&svg(&format!(
        "<defs>{}</defs>{body}",
        defs.replace("PAD", pad)
    )))
}

/// The extra cost of `pad` bytes in one attribute is at least twice
/// them, the markup and one read; drawing the element again, in other
/// viewports, costs nothing more for them.
fn read_once(defs: &str, uses: &str, pad: char) {
    let long = pad.to_string().repeat(1000);
    let extra = |visits| charged(defs, uses, &long, visits) - charged(defs, uses, "", visits);
    let once = extra(1);
    assert!(once >= 2000, "{defs}: {once}");
    assert_eq!(extra(5), once, "{defs}");
}

const RECT: &str = "<rect id='r' width='1' height='1'/>";

/// Every attribute td-svg reads, of every element that reads it, read
/// once however often the element is drawn.
#[test]
fn every_attribute_is_read_once() {
    let used = "<use href='#e'/>";
    let painted = "<rect width='1' height='1' fill='url(#g)'/>";
    let clipped = "<rect width='1' height='1' clip-path='url(#c)'/>";
    let stops = "<stop/><stop offset='1'/>";
    let cases: &[(&str, &str, char)] = &[
        // A nested `svg` and a `symbol`.
        ("<svg id='e' x='PAD1' width='5' height='5'>RECT</svg>", used, ' '),
        ("<svg id='e' y='PAD1' width='5' height='5'>RECT</svg>", used, ' '),
        ("<svg id='e' width='PAD5' height='5'>RECT</svg>", used, ' '),
        ("<svg id='e' width='5' height='PAD5'>RECT</svg>", used, ' '),
        ("<svg id='e' viewBox='PAD0 0 1 1'>RECT</svg>", used, ' '),
        ("<svg id='e' viewBox='0 0 1 2' preserveAspectRatio='PADxMinYMin'>RECT</svg>", used, ' '),
        ("<symbol id='e' viewBox='PAD0 0 1 1'>RECT</symbol>", used, ' '),
        ("<svg id='e' width='5' height='5' overflow='PADvisible'>RECT</svg>", used, ' '),
        // A `use`.
        ("RECT<use id='e' href='PAD#r' x='1'/>", used, ' '),
        ("RECT<use id='e' href='#r' x='PAD1'/>", used, ' '),
        ("RECT<use id='e' href='#r' y='PAD1'/>", used, ' '),
        ("<symbol id='s'>RECT</symbol><use id='e' href='#s' width='PAD5'/>", used, ' '),
        ("<symbol id='s'>RECT</symbol><use id='e' href='#s' height='PAD5'/>", used, ' '),
        // The basic shapes.
        ("<rect id='e' x='PAD1' width='1' height='1'/>", used, ' '),
        ("<rect id='e' y='PAD1' width='1' height='1'/>", used, ' '),
        ("<rect id='e' width='PAD1' height='1'/>", used, ' '),
        ("<rect id='e' width='1' height='PAD1'/>", used, ' '),
        ("<rect id='e' width='2' height='2' rx='PAD1'/>", used, ' '),
        ("<rect id='e' width='2' height='2' ry='PAD1%'/>", used, ' '),
        ("<circle id='e' cx='PAD1' r='1'/>", used, ' '),
        ("<circle id='e' cy='PAD1' r='1'/>", used, ' '),
        ("<circle id='e' r='PAD1%'/>", used, ' '),
        ("<ellipse id='e' cx='PAD1' rx='1' ry='1'/>", used, ' '),
        ("<ellipse id='e' cy='PAD1' rx='1' ry='1'/>", used, ' '),
        ("<ellipse id='e' rx='PAD1%' ry='1'/>", used, ' '),
        ("<ellipse id='e' rx='1' ry='PAD1'/>", used, ' '),
        ("<line id='e' x1='PAD1%' x2='2' stroke='red'/>", used, ' '),
        ("<line id='e' y1='PAD1' x2='2' stroke='red'/>", used, ' '),
        ("<line id='e' x2='PAD2' stroke='red'/>", used, ' '),
        ("<line id='e' x2='1' y2='PAD2%' stroke='red'/>", used, ' '),
        ("<path id='e' d='PADM0 0 L1 1'/>", used, ' '),
        ("<polyline id='e' points='PAD0 0 1 1' stroke='red'/>", used, ' '),
        ("<polygon id='e' points='PAD0 0 1 1 1 0'/>", used, ' '),
        // Style and transform.
        ("<rect id='e' width='1' height='1' fill='PADred'/>", used, ' '),
        ("<rect id='e' width='1' height='1' style='PADfill:red'/>", used, ' '),
        ("<rect id='e' width='1' height='1' class='PADa'/>", used, ' '),
        ("<rect id='e' width='1' height='1' transform='PADscale(2)'/>", used, ' '),
        ("<rect id='ePAD' width='1' height='1'/>", "<rect width='1' height='1'/>", 'x'),
        // Gradients and their stops.
        ("<linearGradient id='g' gradientUnits='xPAD'>STOPS</linearGradient>", painted, 'x'),
        ("<linearGradient id='g' spreadMethod='xPAD'>STOPS</linearGradient>", painted, 'x'),
        ("<linearGradient id='g' gradientTransform='PADscale(2)'>STOPS</linearGradient>", painted, ' '),
        ("<linearGradient id='g' href='PAD#h'/><linearGradient id='h'>STOPS</linearGradient>", painted, ' '),
        ("<linearGradient id='g' x1='PAD0.5'>STOPS</linearGradient>", painted, ' '),
        ("<linearGradient id='g' y1='PAD0.5'>STOPS</linearGradient>", painted, ' '),
        ("<linearGradient id='g' x2='PAD0.5'>STOPS</linearGradient>", painted, ' '),
        ("<linearGradient id='g' y2='PAD0.5'>STOPS</linearGradient>", painted, ' '),
        ("<linearGradient id='g' gradientUnits='userSpaceOnUse' x2='PAD50%'>STOPS</linearGradient>", painted, ' '),
        ("<radialGradient id='g' cx='PAD0.5'>STOPS</radialGradient>", painted, ' '),
        ("<radialGradient id='g' cy='PAD0.5'>STOPS</radialGradient>", painted, ' '),
        ("<radialGradient id='g' gradientUnits='userSpaceOnUse' r='PAD5%'>STOPS</radialGradient>", painted, ' '),
        ("<radialGradient id='g' fx='PAD0.5'>STOPS</radialGradient>", painted, ' '),
        ("<radialGradient id='g' fy='PAD0.5'>STOPS</radialGradient>", painted, ' '),
        ("<radialGradient id='g' fr='PAD0.1'>STOPS</radialGradient>", painted, ' '),
        ("<linearGradient id='g'><stop offset='PAD0.5'/><stop offset='1'/></linearGradient>", painted, ' '),
        ("<linearGradient id='g'><stop stop-color='PADred'/><stop offset='1'/></linearGradient>", painted, ' '),
        // Clips.
        ("<clipPath id='c' clipPathUnits='xPAD'>RECT</clipPath>", clipped, 'x'),
        ("<clipPath id='c' transform='PADscale(2)'>RECT</clipPath>", clipped, ' '),
        ("<clipPath id='c'><rect width='PAD50%' height='1'/></clipPath>", clipped, ' '),
        ("<rect id='q' width='1' height='1'/><clipPath id='c'><use href='PAD#q'/></clipPath>", clipped, ' '),
        ("<rect id='q' width='1' height='1'/><clipPath id='c'><use href='#q' x='PAD1%'/></clipPath>", clipped, ' '),
        // A switch's conditions.
        ("<switch id='e'><rect requiredFeatures='PADx' width='1' height='1'/>RECT</switch>", used, 'x'),
        ("<switch id='e'><rect systemLanguage='PADx' width='1' height='1'/>RECT</switch>", used, 'x'),
    ];
    for (defs, uses, pad) in cases {
        let defs = defs.replace("RECT", RECT).replace("STOPS", stops);
        read_once(&defs, uses, *pad);
    }
    // A `<style>`'s, read once.
    let style = |pad: &str| {
        work(&svg(&format!(
            "<style type='{pad}text/css' media='{pad}screen'>rect{{fill:red}}</style>\
             <rect width='1' height='1'/>"
        )))
    };
    assert!(style(&" ".repeat(1000)) - style("") >= 4000);
}

/// `n` by `n` viewports of their own, each drawing `leaf`.
fn viewports(defs: &str, leaf: &str, n: usize) -> String {
    let inner: String = (1..=n)
        .map(|j| format!("<svg width='{j}%'>{leaf}</svg>"))
        .collect();
    let outer: String = (1..=n)
        .map(|i| format!("<svg viewBox='0 0 {i} 100'><use href='#b'/></svg>"))
        .collect();
    svg(&format!(
        "<defs>{defs}<g id='b'>{inner}</g><g id='a'>{outer}</g></defs><use href='#a'/>"
    ))
}

/// A long attribute, of `defs` with `PAD` a run of `pad`, read once over
/// `n` by `n` viewports: twice its bytes over none, markup and read,
/// besides td-html's steps.
fn read_once_over(defs: &str, leaf: &str, pad: &str, n: usize) {
    let long = pad.repeat(20_000);
    let cost = |pad: &str| own(&viewports(&defs.replace("PAD", pad), leaf, n));
    let bytes = (defs.matches("PAD").count() * long.len()) as u64;
    assert_eq!(cost(&long) - cost(""), 2 * bytes, "{defs}");
}

/// The reviewer's rows, each scaled down: a long attribute of a
/// definition drawn in many viewports is read once.
#[test]
fn a_gradients_long_transform_is_read_once() {
    read_once_over(
        "<linearGradient id='g' gradientUnits='userSpaceOnUse' x2='100%' \
         gradientTransform='PADscale(1)'><stop/><stop offset='1'/></linearGradient>",
        "<rect width='1' height='1' fill='url(#g)'/>",
        " ",
        12,
    );
}

#[test]
fn a_long_aspect_ratio_is_read_once() {
    read_once_over(
        "<svg id='p' viewBox='0 0 1 2' preserveAspectRatio='PADxMinYMid'><rect width='1' height='1'/></svg>",
        "<use href='#p'/>",
        " ",
        16,
    );
}

#[test]
fn a_long_use_offset_is_read_once() {
    read_once_over(
        "<rect id='p' width='1' height='1'/><use id='q' href='#p' x='PAD1%'/>",
        "<use href='#q'/>",
        "0",
        16,
    );
}

#[test]
fn a_long_view_box_is_read_once() {
    read_once_over(
        "<svg id='p' viewBox='0 0 1 1PAD'><rect width='1' height='1'/></svg>",
        "<use href='#p'/>",
        " ",
        16,
    );
}

#[test]
fn a_long_stop_offset_is_read_once() {
    read_once_over(
        "<linearGradient id='g' gradientUnits='userSpaceOnUse' x2='100%'>\
         <stop offset='PAD0.5'/><stop offset='1'/></linearGradient>",
        "<rect width='1' height='1' fill='url(#g)'/>",
        "0",
        12,
    );
}

#[test]
fn a_shapes_long_lengths_are_read_once() {
    read_once_over(
        "<rect id='p' x='PAD1%' width='PAD1%' height='PAD1%' rx='PAD1%'/>",
        "<use href='#p'/>",
        "0",
        16,
    );
}

/// Every child stepped over costs a unit, a comment among them, however
/// often its parent is drawn.
#[test]
fn every_child_stepped_over_is_charged() {
    let at = |comments: usize, uses: usize| {
        svg(&format!(
            "<defs><g id='a'>{}<rect width='1' height='1'/></g></defs>{}",
            "<!---->".repeat(comments),
            "<use href='#a'/>".repeat(uses)
        ))
    };
    assert!(work(&at(2000, 100)) - work(&at(0, 100)) >= 2000 * 100);
    assert_eq!(limited(&at(28_000, 4000)), Limit::Work);
}

/// A `switch` chooses its child once: drawing it again costs the same
/// however many children it steps over to find it, and finding it costs
/// a unit for each.
#[test]
fn a_switch_chooses_once() {
    let cost = |children: usize, uses: usize| {
        work(&svg(&format!(
            "<defs><g id='a'><switch>{}<rect width='1' height='1'/></switch></g></defs>{}",
            "<foreignObject/>".repeat(children),
            "<use href='#a'/>".repeat(uses)
        )))
    };
    let again = |children| cost(children, 3) - cost(children, 2);
    assert_eq!(again(2000), again(0));
    let markup = "<foreignObject/>".len() as u64;
    // Its bytes, its node, and the step over it.
    assert!(cost(2000, 1) - cost(0, 1) >= 2000 * (markup + 2));
}

/// A `<style>`'s text is charged, a comment in it among it.
#[test]
fn a_style_sheet_is_charged() {
    let markup = svg(&format!("<style>/*{}*/</style>", " ".repeat(50_000)));
    assert!(work(&markup) >= 2 * 50_000);
}

/// The document's nodes are charged, those outside the root among them.
#[test]
fn the_documents_nodes_are_charged() {
    let markup = format!("{}{}", "<!---->".repeat(20_000), svg(""));
    assert!(work(&markup) >= markup.len() as u64 + 20_000);
}

/// What each visit costs: a unit per winning declaration applied, and a
/// visit's own and its op's.
#[test]
fn each_visit_is_charged() {
    let properties = [
        "fill='red'",
        "fill-opacity='1'",
        "fill-rule='nonzero'",
        "stroke='none'",
        "stroke-width='1'",
        "stroke-opacity='1'",
        "stroke-linejoin='miter'",
        "stroke-linecap='butt'",
        "stroke-miterlimit='4'",
        "stroke-dasharray='none'",
        "stroke-dashoffset='0'",
        "color='red'",
        "visibility='visible'",
        "pointer-events='auto'",
        "clip-rule='nonzero'",
        "opacity='1'",
        "display='inline'",
        "overflow='hidden'",
        "stop-color='red'",
        "stop-opacity='1'",
        "clip-path='none'",
    ];
    let per_use = |attributes: &str| {
        let at = |uses: usize| {
            own(&svg(&format!(
                "<defs><rect id='p' width='1' height='1' {attributes}/></defs>{}",
                "<use href='#p'/>".repeat(uses)
            )))
        };
        at(3) - at(2)
    };
    let all = per_use(&properties.join(" "));
    let none = per_use("");
    assert_eq!(all - none, properties.len() as u64);
    // A use costs exactly this: the use's visit and the rect's, and its
    // op, at 8 each (24), its 16 bytes of markup and node (17), its
    // reads (its href's 5 bytes and the passes), its step, its cycle
    // check and its lookup. A change to any charge changes it.
    assert_eq!(none, 64);
}

/// A shape read again in another viewport costs its segments again.
#[test]
fn each_segment_is_charged() {
    let per_visit = |width: &str| {
        let at = |visits: usize| {
            let body: String = (1..=visits)
                .map(|k| format!("<svg width='{k}'><use href='#r'/></svg>"))
                .collect();
            work(&svg(&format!(
                "<defs><rect id='r' width='{width}' height='1'/></defs>{body}"
            )))
        };
        at(3) - at(2)
    };
    // A move, three lines and a close.
    assert_eq!(per_visit("1%") - per_visit("1"), 5);
}

/// A transform no drawing holds, a singular one among them, drops what
/// it applies to.
#[test]
fn a_singular_transform_drops_its_subtree() {
    for transform in ["scale(0)", "matrix(1 1 1 1 0 0)", "scale(1 0)"] {
        let drawing = read(&svg(&format!(
            "<g transform='{transform}'><rect width='1' height='1'/></g>\
             <rect width='1' height='1' transform='{transform}'/>"
        )));
        assert!(drawing.ops().is_empty(), "{transform}");
    }
}

/// The clip work is refused at one past its bound.
#[test]
fn the_clip_work_is_refused_one_past_its_bound() {
    let clip = |id: &str, segments: usize| {
        format!(
            "<clipPath id='{id}'><path d='M0 0{} Z'/></clipPath>",
            " L1 1".repeat(segments - 2)
        )
    };
    let at = |last: &str| {
        let rects: String = (0..MAX_CLIP_WORK / 64 - 1)
            .map(|n| format!("<rect x='{n}' width='1' height='1' clip-path='url(#c)'/>"))
            .collect();
        svg(&format!(
            "{}{}{rects}<rect y='5' width='1' height='1' clip-path='url(#{last})'/>",
            clip("c", 64),
            clip("d", 65)
        ))
    };
    assert_eq!(shapes(&read(&at("c"))).len(), MAX_CLIP_WORK / 64);
    assert_eq!(limited(&at("d")), Limit::ClipWork);
}

/// A square cap reaches √2 of its half width past the path's ends.
#[test]
fn a_square_cap_reaches_past_the_ends() {
    let drawing = read(&svg(
        "<g opacity='0.5'><line x2='10' y2='10' stroke='red' stroke-width='2' \
         stroke-linejoin='round' stroke-linecap='square'/></g>",
    ));
    let bounds = push_bounds(&drawing.ops()[0]);
    assert!(
        bounds.x + bounds.width >= 10.0 + std::f32::consts::SQRT_2 - 1e-4,
        "{bounds:?}"
    );
}

/// A media list td-css refuses matches nothing, and one it had not the
/// memory for is refused: no budget draws what a larger one would not.
#[test]
fn a_media_list_refused_never_matches() {
    let at = |media: &str| {
        let drawing = read(&svg(&format!(
            "<style media='{media}'>rect{{fill:red}}</style><rect width='1' height='1'/>"
        )));
        fill_color(&shapes(&drawing)[0])
    };
    assert_eq!(at("screen"), Some(RED));
    assert_eq!(
        at(&format!("screen{}", " ".repeat(5000))),
        Some(Rgba::BLACK)
    );
    assert_eq!(at("screen and (bogus: 1)"), Some(Rgba::BLACK));
    let markup = svg(
        "<style media='screen and (min-width: 10px)'>rect{fill:red}</style>\
         <rect width='1' height='1'/>",
    );
    let full = dump(&read(&markup));
    let mut refusals = 0;
    for limit in (256..2048).map(|n| 8 * n) {
        let memory = Budget::with_reservation_limit(limit, usize::MAX).unwrap();
        match parse(&markup, &memory, Options::default()) {
            Ok(drawing) => assert_eq!(dump(&drawing), full, "{limit}"),
            Err(Error::Memory) => refusals += 1,
            Err(other) => panic!("{limit}: {other:?}"),
        }
    }
    assert!(refusals > 0);
}

/// A union of rectangles stays within the bound, rounded outward once:
/// it holds every one, and does not drift past them as it grows.
#[test]
fn a_union_stays_within_the_bound() {
    let wide = Rect {
        x: -5.0e8,
        y: 0.0,
        width: 1.0,
        height: 1.0,
    }
    .union(Rect {
        x: 5.0e8,
        y: 0.0,
        width: 64.0,
        height: 1.0,
    });
    assert!(wide.width <= MAX_VALUE, "{wide:?}");
    assert!(f64::from(wide.x) + f64::from(wide.width) <= f64::from(MAX_VALUE) / 2.0);
    // Many rectangles in one layer.
    let mut seed = 0x1234_5678_9abc_def0u64;
    let mut next = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    let rects: String = (0..1000)
        .map(|_| {
            let x = ((next() % 2_000_001) as f64 / 1_000_000.0 - 1.0) * 5.0e8;
            let w = (next() % 1000) as f64 * 500.0;
            format!(
                "<rect x='{}' width='{}' height='1'/>",
                x.min(5.0e8 - w) as f32,
                w as f32
            )
        })
        .collect();
    let drawing = read(&format!(
        "<svg xmlns='http://www.w3.org/2000/svg'><g opacity='0.5'>{rects}</g></svg>"
    ));
    let right = shapes(&drawing)
        .iter()
        .map(|s| f64::from(s.bounds.x) + f64::from(s.bounds.width))
        .fold(f64::MIN, f64::max);
    let bounds = push_bounds(&drawing.ops()[0]);
    let held = f64::from(bounds.x) + f64::from(bounds.width);
    assert!(held >= right && held <= right + 64.0, "{held} {right}");
    assert!(bounds.width <= MAX_VALUE);
}

/// A definition that read no percentage is one for every viewport: one
/// object-bounding-box gradient over more viewports than `MAX_GRADIENTS`
/// is one gradient. One that read a percentage is read per viewport.
#[test]
fn a_definition_is_per_viewport_only_if_it_reads_one() {
    let at = |gradient: &str, viewports: usize| {
        let body: String = (1..=viewports)
            .map(|k| {
                format!("<svg width='{k}' height='{k}'><rect width='1' height='1' fill='url(#g)'/></svg>")
            })
            .collect();
        read(&svg(&format!(
            "<linearGradient id='g' {gradient}><stop/><stop offset='1' stop-color='red'/>\
             </linearGradient>{body}"
        )))
    };
    let gradients =
        |drawing: &Drawing| (0..).take_while(|n| drawing.gradient(*n).is_some()).count();
    assert_eq!(gradients(&at("", MAX_GRADIENTS + 1)), 1);
    assert_eq!(
        gradients(&at(
            "gradientUnits='userSpaceOnUse' x2='5'",
            MAX_GRADIENTS + 1
        )),
        1
    );
    assert_eq!(gradients(&at("gradientUnits='userSpaceOnUse'", 3)), 3);
    assert_eq!(
        gradients(&at("gradientUnits='userSpaceOnUse' x2='50%'", 3)),
        3
    );
    // And a clip, by its shapes' lengths.
    let clips = |rect: &str| {
        let body: String = (1..=MAX_CLIPS + 1)
            .map(|k| {
                format!("<svg width='{k}' height='{k}'><rect width='1' height='1' clip-path='url(#c)'/></svg>")
            })
            .collect();
        let drawing = read(&svg(&format!("<clipPath id='c'>{rect}</clipPath>{body}")));
        (0..).take_while(|n| drawing.clip(*n).is_some()).count()
    };
    // The clip, and the viewports' unit square.
    assert_eq!(clips("<rect width='5' height='5'/>"), 2);
    assert_eq!(limited(&svg(&format!(
        "<clipPath id='c'><rect width='50%' height='5'/></clipPath>{}",
        (1..=MAX_CLIPS + 1)
            .map(|k| format!("<svg width='{k}' height='{k}'><rect width='1' height='1' clip-path='url(#c)'/></svg>"))
            .collect::<String>()
    ))), Limit::Clips);
}

/// An environment past td-css's bounds is clamped to them: a root wider
/// than td-css evaluates still evaluates its `<style media>`.
#[test]
fn a_huge_root_still_evaluates_media() {
    let drawing = read(
        "<svg xmlns='http://www.w3.org/2000/svg' width='2000000' height='10'>\
         <style media='(min-width: 100px)'>rect{fill:red}</style>\
         <rect width='1' height='1'/></svg>",
    );
    assert_eq!(fill_color(&shapes(&drawing)[0]), Some(RED));
}

/// Percentage stroke widths, offsets and dashes are inherited as
/// percentages, and resolved against the shape's own viewport.
#[test]
fn stroke_percentages_resolve_at_the_shape() {
    let drawing = read(
        "<svg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 1000 1000'>\
         <g stroke='red' stroke-width='2%' stroke-dashoffset='2%' stroke-dasharray='2%'>\
         <svg viewBox='0 0 50 50'><path d='M0 0 H 10'/></svg></g></svg>",
    );
    let stroke = shapes(&drawing)[0].stroke.unwrap();
    assert!(close(stroke.width, 1.0), "{stroke:?}");
    assert!(close(stroke.dash_offset, 1.0), "{stroke:?}");
    assert_eq!(drawing.dashes(stroke.dashes), [1.0, 1.0]);
}

/// A `use`'s x and y are a translation after its transform, which its
/// own clip is under.
#[test]
fn a_uses_offset_is_under_its_clip() {
    let (drawing, shape) = one("<defs><rect id='r' width='9' height='9'/></defs>\
         <clipPath id='c'><rect width='5' height='5'/></clipPath>\
         <use href='#r' x='10' transform='scale(2)' clip-path='url(#c)'/>");
    let uses = clip_uses(&drawing, &shape);
    assert_eq!(uses.len(), 1);
    assert_eq!(uses[0].transform, shape.transform);
    assert_eq!(
        shape.transform,
        Transform::scale(2.0, 2.0).then_inner(Transform::translate(10.0, 0.0))
    );
}

/// Nested viewports axis-aligned to each other are one clip, their
/// rectangles intersected, so an author's clip within them is kept.
#[test]
fn aligned_viewports_merge_their_clips() {
    let body = format!(
        "<clipPath id='c'><rect width='5' height='5'/></clipPath>{}\
         <rect width='9' height='9' clip-path='url(#c)'/>{}",
        "<svg x='1' width='50' height='50'>".repeat(MAX_CLIP_NEST + 1),
        "</svg>".repeat(MAX_CLIP_NEST + 1)
    );
    let (drawing, shape) = one(&body);
    let uses = clip_uses(&drawing, &shape);
    assert_eq!(uses.len(), 2);
    assert_eq!(
        uses[0].bounds,
        Rect {
            x: 5.0,
            y: 0.0,
            width: 46.0,
            height: 50.0
        }
    );
    assert_eq!(uses[0].transform, Transform::IDENTITY);
    // Viewports that do not meet clip everything.
    assert!(read(&svg(
        "<svg width='5' height='5'><svg x='10' width='5' height='5'>\
         <rect width='1' height='1'/></svg></svg>"
    ))
    .ops()
    .is_empty());
}

/// An `svg` or `symbol` whose `overflow` is visible or auto does not clip
/// to its viewport.
#[test]
fn overflow_visible_does_not_clip() {
    let uses = |attributes: &str| {
        let (drawing, shape) = one(&format!(
            "<svg width='5' height='5' {attributes}><rect width='9' height='9'/></svg>"
        ));
        clip_uses(&drawing, &shape).len()
    };
    assert_eq!(uses(""), 1);
    assert_eq!(uses("overflow='hidden'"), 1);
    assert_eq!(uses("overflow='visible'"), 0);
    assert_eq!(uses("overflow='auto'"), 0);
    assert_eq!(uses("style='overflow:visible'"), 0);
    let (drawing, shape) = one(
        "<defs><symbol id='s' overflow='visible'><rect width='9' height='9'/></symbol></defs>\
         <use href='#s' width='5' height='5'/>",
    );
    assert!(clip_uses(&drawing, &shape).is_empty());
}

/// An opacity of zero draws nothing, but what it holds still counts
/// toward an enclosing group's bounding box.
#[test]
fn a_zero_opacity_draws_nothing_but_counts() {
    assert!(
        read(&svg("<g opacity='0'><rect width='1' height='1'/></g>"))
            .ops()
            .is_empty()
    );
    assert!(read(&svg("<rect width='1' height='1' opacity='0'/>"))
        .ops()
        .is_empty());
    let (drawing, shape) = one(
        "<clipPath id='c' clipPathUnits='objectBoundingBox'><rect width='1' height='1'/></clipPath>\
         <g clip-path='url(#c)'><g opacity='0'><rect width='100' height='10'/></g>\
         <rect width='10' height='10'/></g>",
    );
    assert_eq!(clip_uses(&drawing, &shape)[0].bounds.width, 100.0);
}

/// A clip's children inherit what its `display` computes to, though it
/// does not apply to the clip itself.
#[test]
fn a_clips_display_is_inherited_but_not_applied() {
    let shapes_of = |markup: &str| {
        let drawing = read(&svg(markup));
        let shape = shapes(&drawing)[0];
        let clip = drawing.clip(clip_uses(&drawing, &shape)[0].clip).unwrap();
        drawing.clip_shapes(clip.shapes).len()
    };
    assert_eq!(
        shapes_of(
            "<clipPath id='c' display='none'><rect width='5' height='5'/></clipPath>\
             <rect width='9' height='9' clip-path='url(#c)'/>"
        ),
        1
    );
    assert_eq!(
        shapes_of(
            "<clipPath id='c' display='none'><rect width='5' height='5' display='inherit'/>\
             </clipPath><rect width='9' height='9' clip-path='url(#c)'/>"
        ),
        0
    );
}

/// Each attribute a read passes is charged, read or not.
#[test]
fn every_attribute_passed_is_charged() {
    // td-html's bound is 256 a tag.
    let at = |count: usize| {
        let unread: String = (0..count).map(|n| format!(" a{n:03}=''")).collect();
        svg(&format!("<rect width='1' height='1'{unread}/>").repeat(100))
    };
    let markup = (at(250).len() - at(0).len()) as u64;
    // Each of a rect's reads of an attribute it lacks passes every one,
    // and its presentation attributes are read in one pass.
    assert!(
        work(&at(250)) - work(&at(0)) >= markup + 10 * 250 * 100,
        "{}",
        work(&at(250)) - work(&at(0)) - markup
    );
}

/// A definition's children are each charged as its reads step over them.
#[test]
fn a_definitions_children_are_charged() {
    let comments = "<!---->".repeat(2000);
    let cost = |inner: &str| {
        let markup = |inner: &str| {
            svg(&format!(
                "<linearGradient id='g'>{inner}<stop/><stop offset='1'/></linearGradient>\
                 <clipPath id='c'>{inner}<rect width='1' height='1'/></clipPath>\
                 <rect width='1' height='1' fill='url(#g)' clip-path='url(#c)'/>"
            ))
        };
        let (with, without) = (markup(inner), markup(""));
        work(&with) - work(&without) - (with.len() - without.len()) as u64
    };
    // Their nodes, then finding the stops, reading them, and reading
    // the clip.
    assert!(
        cost(&comments) >= 2 * 2000 + 3 * 2000,
        "{}",
        cost(&comments)
    );
}

/// A key looked up among a sheet's selectors costs its bytes per step of
/// the search.
#[test]
fn a_class_key_is_charged_per_search_step() {
    let cost = |class: &str| {
        work(&svg(&format!(
            "<style>.b{{fill:red}}</style><rect class='{class}' width='1' height='1'/>"
        )))
    };
    let long = "x".repeat(1000);
    // The markup, the read, and two steps of a search among one selector.
    assert!(cost(&long) - cost("") >= 4 * 1000);
}

/// A `use`'s cycle check walks up the tree from it, a unit a step, and a
/// definition's style walks up from it.
#[test]
fn walking_up_the_tree_is_charged() {
    let per_use = |depth: usize| {
        let at = |uses: usize| {
            work(&svg(&format!(
                "<defs><rect id='r' width='1' height='1'/></defs>{}{}{}",
                "<g>".repeat(depth),
                "<use href='#r'/>".repeat(uses),
                "</g>".repeat(depth)
            )))
        };
        at(3) - at(2)
    };
    assert!(per_use(50) - per_use(1) >= 49);
    let per_viewport = |depth: usize| {
        let at = |viewports: usize| {
            let body: String = (1..=viewports)
                .map(|k| {
                    format!("<svg width='{k}'><rect width='1' height='1' fill='url(#g)'/></svg>")
                })
                .collect();
            work(&svg(&format!(
                "{}<linearGradient id='g' gradientUnits='userSpaceOnUse'><stop/></linearGradient>{}{body}",
                "<g>".repeat(depth),
                "</g>".repeat(depth)
            )))
        };
        at(3) - at(2)
    };
    // A step, and a visit to style each ancestor.
    assert!(per_viewport(50) - per_viewport(1) >= 49 * (8 + 1));
}

/// Each clip use waiting for its group's box is passed when a group
/// settles, a unit each.
#[test]
fn pending_clip_uses_are_charged() {
    let obb = "<clipPath id='c' clipPathUnits='objectBoundingBox'><rect width='1' height='1'/></clipPath>\
               <clipPath id='d'><rect width='1' height='1'/></clipPath>";
    let at = |count: usize| {
        let waiting: String = (0..count)
            .map(|n| format!("<rect x='{n}' width='1' height='1' clip-path='url(#d)'/>"))
            .collect();
        let groups = "<g clip-path='url(#c)'><rect width='1' height='1'/></g>".repeat(count);
        work(&svg(&format!(
            "{obb}<g clip-path='url(#c)'>{waiting}{groups}</g>"
        )))
    };
    // A group passes only the uses written while it was open: linear.
    let (one, two) = (at(1000) - at(0), at(2000) - at(1000));
    assert!(two < one + one / 10, "{one} {two}");
    // 6000 such groups in a group read within the default work.
    let many = svg(&format!(
        "{obb}<g clip-path='url(#c)'>{}</g>",
        "<g clip-path='url(#c)'><rect width='1' height='1'/></g>".repeat(6000)
    ));
    assert_eq!(shapes(&read(&many)).len(), 6000);
}

/// A lookup in the gradient index costs about the same whichever entry
/// it finds: none is a scan of the entries.
#[test]
fn a_lookup_does_not_scan() {
    let at = |last: &str| {
        let mut body = String::new();
        for n in 100..300 {
            body.push_str(&format!(
                "<linearGradient id='g{n}'><stop/><stop offset='1'/></linearGradient>\
                 <rect width='1' height='1' fill='url(#g{n})'/>"
            ));
        }
        work(&svg(&format!(
            "{body}{}",
            format!("<rect width='1' height='1' fill='url(#{last})'/>").repeat(20)
        )))
    };
    let (first, last) = (at("g100"), at("g299"));
    assert!(first.abs_diff(last) < 20 * 16, "{first} {last}");
}

/// A class is charged its bytes for each class a selector tried wants:
/// a long class against many compound selectors meets the bound.
#[test]
fn a_class_is_charged_per_selector_tried() {
    let at = |padding: usize| {
        let class = format!("a{}", " x".repeat(padding));
        svg(&format!(
            "<style>{}</style><rect class='{class}' width='1' height='1'/>",
            ".a.zz{fill:red}".repeat(MAX_SELECTORS)
        ))
    };
    let class = |padding: usize| (1 + 2 * padding) as u64;
    // Each selector tests its two classes against the whole class.
    assert!(work(&at(500)) - work(&at(0)) >= MAX_SELECTORS as u64 * 2 * (class(500) - 1));
    assert_eq!(limited(&at(450_000)), Limit::Work);
}

/// Each selector tried under an element's key is charged: many elements
/// sharing an id that many selectors are keyed by meet the bound.
#[test]
fn a_selector_tried_under_a_key_is_charged() {
    let at = |elements: usize| {
        svg(&format!(
            "<style>{}</style>{}",
            "#x.zz{fill:red}".repeat(MAX_SELECTORS),
            "<g id='x'/>".repeat(elements)
        ))
    };
    assert!(work(&at(200)) - work(&at(100)) >= 100 * MAX_SELECTORS as u64);
    assert_eq!(limited(&at(30_000)), Limit::Work);
}

/// A definition that read a percentage of one axis is read once per size
/// of that axis: viewports that differ only in height are two, and ones
/// that differ only in width one.
#[test]
fn a_definition_is_keyed_by_the_axes_it_reads() {
    let gradients = |sizes: &[(u32, u32)]| {
        let body: String = sizes
            .iter()
            .map(|(w, h)| {
                format!(
                    "<svg width='{w}' height='{h}'><rect width='1' height='1' fill='url(#g)'/></svg>"
                )
            })
            .collect();
        let drawing = read(&svg(&format!(
            "<linearGradient id='g' gradientUnits='userSpaceOnUse' x2='0' y2='50%'>\
             <stop/><stop offset='1' stop-color='red'/></linearGradient>{body}"
        )));
        (0..)
            .map_while(|n| drawing.gradient(n))
            .map(|g| match g.kind {
                GradientKind::Linear { y2, .. } => y2,
                other => panic!("{other:?}"),
            })
            .collect::<Vec<f32>>()
    };
    assert_eq!(gradients(&[(10, 10), (10, 20)]), [5.0, 10.0]);
    assert_eq!(gradients(&[(10, 10), (20, 10), (30, 10)]), [5.0]);
}

/// A clip whose shape was drawn first in the same viewport is still read
/// per viewport when that shape read a percentage of it.
#[test]
fn a_cached_geometry_still_marks_its_viewport() {
    let body: String = [10, 20]
        .iter()
        .map(|w| {
            format!(
                "<svg width='{w}' height='10'><use href='#q'/>\
                 <rect width='1' height='1' clip-path='url(#c)'/></svg>"
            )
        })
        .collect();
    let drawing = read(&svg(&format!(
        "<defs><rect id='q' width='50%' height='1'/></defs>\
         <clipPath id='c'><use href='#q'/></clipPath>{body}"
    )));
    let widths: Vec<f32> = shapes(&drawing)
        .iter()
        .flat_map(|s| clip_uses(&drawing, s))
        .filter_map(|u| {
            let clip = drawing.clip(u.clip)?;
            let shape = drawing.clip_shapes(clip.shapes).first().copied()?;
            match drawing.segments(shape.path).get(1) {
                Some(Segment::Line((x, _))) if clip.units == Units::UserSpaceOnUse => Some(*x),
                _ => None,
            }
        })
        .collect();
    assert_eq!(widths, [5.0, 10.0]);
}

/// The work of small documents, exactly, besides td-html's steps: the
/// charges are the contract, and a change to any is a change to these.
#[test]
fn the_work_of_small_documents_is_pinned() {
    let pins: &[(&str, u64)] = &[
        // Sheets: palette scan (three rules and six prelude components),
        // their rules, declarations, preludes and spans applied,
        // matching and its sorts, and a `style` attribute's declarations.
        (
            "<style>rect{fill:red;stroke:blue}.a,#b{fill:green !important}*{opacity:.5}</style>\
             <rect id='b' class='a' width='1' height='1' style='stroke-width:2;fill:red'/>\
             <rect class='a' width='2' height='2'/>",
            793,
        ),
        // Gradients: a chain of two links, a miss per viewport.
        (
            "<linearGradient id='g' href='#h' gradientUnits='userSpaceOnUse' x2='50%'/>\
             <linearGradient id='h'><stop/><stop offset='1'/></linearGradient>\
             <svg width='10'><rect width='1' height='1' fill='url(#g)'/></svg>\
             <svg width='20'><rect width='1' height='1' fill='url(#g)'/></svg>",
            815,
        ),
        // Clips: a miss per viewport, and ids sorted.
        (
            "<clipPath id='c'><rect width='50%' height='1'/></clipPath>\
             <svg id='s' width='10'><rect id='r' width='1' height='1' clip-path='url(#c)'/></svg>\
             <svg width='20'><rect width='1' height='1' clip-path='url(#c)'/></svg>",
            703,
        ),
        // An object-bounding-box group's pending uses.
        (
            "<clipPath id='c' clipPathUnits='objectBoundingBox'><rect width='1' height='1'/></clipPath>\
             <g clip-path='url(#c)'><rect width='1' height='1'/><g clip-path='url(#c)'>\
             <rect x='1' width='1' height='1' fill='red'/></g></g>",
            641,
        ),
    ];
    let measured: Vec<u64> = pins.iter().map(|(body, _)| own(&svg(body))).collect();
    let pinned: Vec<u64> = pins.iter().map(|(_, work)| *work).collect();
    assert_eq!(measured, pinned);
}

/// Matching sorts what it matched twice, each charged a comparison per
/// entry per step: rules every element matches, many over many, meet
/// the bound.
#[test]
fn matched_rules_are_charged_their_sorts() {
    let at = |rules: usize, rects: usize| {
        svg(&format!(
            "<style>{}</style>{}",
            "*{}rect{}".repeat(rules),
            "<rect width='1' height='1'/>".repeat(rects)
        ))
    };
    assert_eq!(limited(&at(2048, 2000)), Limit::Work);
    // Per rect, 4096 matches sorted, then the 4096 rules kept sorted:
    // 12 steps each.
    let per_rect = work(&at(2048, 3)) - work(&at(2048, 2));
    assert!(per_rect >= 2 * 4096 * 12, "{per_rect}");
}

/// Each shape drawn, as what of it can follow its viewport: its path,
/// transform and bounds, its fill's gradient, and its clips.
fn drawn_as(drawing: &Drawing) -> Vec<String> {
    shapes(drawing)
        .iter()
        .map(|shape| {
            let mut out = format!(
                "{:?} {:?} {:?}",
                drawing.segments(shape.path),
                shape.transform,
                shape.bounds
            );
            if let Some(Fill {
                paint: Paint::Gradient(index),
                ..
            }) = shape.fill
            {
                out.push_str(&format!(" {:?}", drawing.gradient(index).unwrap().kind));
            }
            for clip_use in drawing.clip_uses(shape.clip) {
                out.push_str(&format!(" {:?} {:?}", clip_use.bounds, clip_use.transform));
                let clip = drawing.clip(clip_use.clip).unwrap();
                for clip_shape in drawing.clip_shapes(clip.shapes) {
                    out.push_str(&format!(
                        " {:?} {:?}",
                        clip_shape.transform,
                        drawing.segments(clip_shape.path)
                    ));
                }
            }
            out
        })
        .collect()
}

/// Every percentage length td-svg reads is of its own axis of the
/// viewport: drawn in viewports of 10 by 10, 10 by 20 and 20 by 10, one
/// definition, the drawing changes across widths for a width's, across
/// heights for a height's, and across both for a diagonal's, and nowhere
/// else, however its reading is kept.
#[test]
fn every_percentage_follows_its_own_axis() {
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Axis {
        Width,
        Height,
        Both,
    }
    use Axis::*;
    let rect = "<rect id='r' width='1' height='1'/>";
    let painted = "<rect id='e' width='1' height='1' fill='url(#g)'/>";
    let clipped = "<rect id='e' width='9' height='9' clip-path='url(#c)'/>";
    let linear = |attributes: &str| {
        format!(
            "<linearGradient id='g' gradientUnits='userSpaceOnUse' {attributes}>\
             <stop/><stop offset='1' stop-color='red'/></linearGradient>{painted}"
        )
    };
    let radial = |attributes: &str| {
        format!(
            "<radialGradient id='g' gradientUnits='userSpaceOnUse' {attributes}>\
             <stop/><stop offset='1' stop-color='red'/></radialGradient>{painted}"
        )
    };
    let clip = |children: &str| format!("{rect}<clipPath id='c'>{children}</clipPath>{clipped}");
    let cases: Vec<(String, Axis)> = vec![
        // The basic shapes.
        ("<rect id='e' x='10%' width='5' height='5'/>".into(), Width),
        ("<rect id='e' y='10%' width='5' height='5'/>".into(), Height),
        ("<rect id='e' width='10%' height='5'/>".into(), Width),
        ("<rect id='e' width='5' height='10%'/>".into(), Height),
        ("<rect id='e' width='5' height='5' rx='10%'/>".into(), Width),
        (
            "<rect id='e' width='5' height='5' ry='10%'/>".into(),
            Height,
        ),
        ("<circle id='e' cx='10%' r='1'/>".into(), Width),
        ("<circle id='e' cy='10%' r='1'/>".into(), Height),
        ("<circle id='e' r='10%'/>".into(), Both),
        ("<ellipse id='e' cx='10%' rx='1' ry='1'/>".into(), Width),
        ("<ellipse id='e' cy='10%' rx='1' ry='1'/>".into(), Height),
        ("<ellipse id='e' rx='10%' ry='1'/>".into(), Width),
        ("<ellipse id='e' rx='1' ry='10%'/>".into(), Height),
        ("<line id='e' x1='10%' x2='5' stroke='red'/>".into(), Width),
        ("<line id='e' y1='10%' x2='5' stroke='red'/>".into(), Height),
        ("<line id='e' x2='10%' y2='5' stroke='red'/>".into(), Width),
        ("<line id='e' x2='5' y2='10%' stroke='red'/>".into(), Height),
        // A `use`, a nested `svg` and a used `symbol`.
        (format!("{rect}<use id='e' href='#r' x='10%'/>"), Width),
        (format!("{rect}<use id='e' href='#r' y='10%'/>"), Height),
        (
            "<svg id='e' x='10%' width='5' height='5'><rect width='9' height='9'/></svg>".into(),
            Width,
        ),
        (
            "<svg id='e' y='10%' width='5' height='5'><rect width='9' height='9'/></svg>".into(),
            Height,
        ),
        (
            "<svg id='e' width='10%' height='5'><rect width='9' height='9'/></svg>".into(),
            Width,
        ),
        (
            "<svg id='e' width='5' height='10%'><rect width='9' height='9'/></svg>".into(),
            Height,
        ),
        (
            "<symbol id='s' viewBox='0 0 1 1'><rect width='1' height='1'/></symbol>\
             <use id='e' href='#s' width='10%' height='5'/>"
                .into(),
            Width,
        ),
        (
            "<symbol id='s' viewBox='0 0 1 1'><rect width='1' height='1'/></symbol>\
             <use id='e' href='#s' width='5' height='10%'/>"
                .into(),
            Height,
        ),
        // Gradients.
        (linear("x1='10%' y1='0' x2='5' y2='5'"), Width),
        (linear("x1='0' y1='10%' x2='5' y2='5'"), Height),
        (linear("x1='0' y1='0' x2='10%' y2='5'"), Width),
        (linear("x1='0' y1='0' x2='5' y2='10%'"), Height),
        (radial("cx='10%' cy='1' r='5' fx='1' fy='1' fr='0'"), Width),
        (radial("cx='1' cy='10%' r='5' fx='1' fy='1' fr='0'"), Height),
        (radial("cx='1' cy='1' r='50%' fx='1' fy='1' fr='0'"), Both),
        (radial("cx='1' cy='1' r='5' fx='10%' fy='1' fr='0'"), Width),
        (radial("cx='1' cy='1' r='5' fx='1' fy='10%' fr='0'"), Height),
        (radial("cx='1' cy='1' r='5' fx='1' fy='1' fr='10%'"), Both),
        // Defaults that are percentages.
        (linear("x1='0' y1='0' y2='5'"), Width),
        (radial("cy='1' r='5' fx='1' fy='1' fr='0'"), Width),
        (radial("cx='1' r='5' fx='1' fy='1' fr='0'"), Height),
        (radial("cx='1' cy='1' fx='1' fy='1' fr='0'"), Both),
        // Clips: a child's lengths, a `use`'s offset, and both at once.
        (clip("<rect width='10%' height='1'/>"), Width),
        (clip("<rect width='1' height='10%'/>"), Height),
        (clip("<use href='#r' x='10%'/>"), Width),
        (clip("<use href='#r' y='10%'/>"), Height),
        (
            clip("<rect width='10%' height='1'/><rect width='1' height='10%'/>"),
            Both,
        ),
        (
            clip("<rect width='1' height='10%'/><rect width='10%' height='1'/>"),
            Both,
        ),
    ];
    for (defs, axis) in cases {
        // Each viewport drawn twice, and the shape before the clip.
        let viewport = |(w, h): (u32, u32)| {
            format!(
                "<svg width='{w}' height='{h}' overflow='visible'><use href='#e'/><use href='#e'/></svg>"
            )
        };
        let views = [(10, 10), (10, 20), (20, 10), (10, 10)];
        let body: String = views.iter().map(|v| viewport(*v)).collect();
        let drawing = read(&svg(&format!("<defs>{defs}</defs>{body}")));
        let drawn = drawn_as(&drawing);
        assert_eq!(drawn.len(), 2 * views.len(), "{defs}");
        for pair in drawn.chunks(2) {
            assert_eq!(pair[0], pair[1], "{defs}");
        }
        let (square, tall, wide, again) = (&drawn[0], &drawn[2], &drawn[4], &drawn[6]);
        assert_eq!(square, again, "{defs}");
        let across_heights = square != tall;
        let across_widths = square != wide;
        let changes = match (across_widths, across_heights) {
            (true, false) => Some(Width),
            (false, true) => Some(Height),
            (true, true) => Some(Both),
            (false, false) => None,
        };
        assert_eq!(changes, Some(axis), "{defs}");
    }
}

/// What a reading read of its box beyond fitting: inline, a root with
/// no viewBox, whose viewport the box is, and a `<style media>` read
/// against the box; neither with no box, nor a viewBox's root with no
/// media, nor an image's root, whose box `fit` alone stretches onto.
#[test]
fn a_reading_says_whether_it_read_its_box() {
    let read = |root: &str, body: &str, image: bool, object: Option<(f32, f32)>| {
        let markup = format!("<svg xmlns='http://www.w3.org/2000/svg' {root}>{body}</svg>");
        let options = Options {
            image,
            object,
            ..Options::default()
        };
        parse(&markup, &budget(), options).unwrap().read_box()
    };
    let boxed = Some((20.0, 0.0));
    let rect = "<rect width='1' height='1'/>";
    let media =
        "<style media='(max-width: 20px)'>rect{fill:red}</style><rect width='1' height='1'/>";
    assert!(!read("viewBox='0 0 2 1'", rect, false, boxed));
    assert!(read("width='10' height='5'", rect, false, boxed));
    assert!(read("viewBox='0 0 2 1'", media, false, boxed));
    assert!(read("viewBox='0 0 2 1'", media, true, boxed));
    assert!(!read("width='10' height='5'", rect, true, boxed));
    assert!(!read("width='10' height='5'", media, false, None));
}

/// An image with no viewBox read into a box is fitted as if it had one
/// of its width and height, each the box's where it gives none: that
/// viewport is the box's, so its reading read the box, and drawn at
/// another box it is not what reading it there gives. One whose width
/// and height are both absolute did not.
#[test]
fn an_images_viewport_taken_from_its_box_is_read_of_it() {
    let read = |root: &str| {
        let markup = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' {root}><rect width='10' height='10'/></svg>"
        );
        let options = Options {
            image: true,
            object: Some((20.0, 20.0)),
            ..Options::default()
        };
        parse(&markup, &budget(), options).unwrap().read_box()
    };
    assert!(read(""));
    assert!(read("width='10'"));
    assert!(read("width='50%' height='10'"));
    assert!(!read("width='10' height='10'"));
}
