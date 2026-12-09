//! Absolutely and fixed positioned boxes (DESIGN.md §5, "Positioning").
//! Each scalar advances 8 px and a 16 px line is 20 px tall, in an 800
//! by 600 viewport, so places are worked by hand.
#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]
// Wrapped so the allocation guard reads it as test code.
#[cfg(test)]
mod cases {
    use crate::block::*;
    use crate::inline::FontLine;
    use crate::Limits;
    use td_css::{Origin, StyleSet, HTML_UA_CSS};

    struct Metrics;
    impl FontMetrics for Metrics {
        fn advance(&mut self, _: &ComputedStyle, _: char) -> u32 {
            8 * 64
        }
        fn line(&mut self, s: &ComputedStyle) -> FontLine {
            FontLine {
                height: (s.font_size() * 80.0) as u32,
                baseline: (s.font_size() * 60.0) as u32,
            }
        }
    }

    fn sheets(css: &str) -> StyleSet {
        StyleSet::new(&[
            (Origin::UserAgent, HTML_UA_CSS),
            (Origin::Author, "*{margin:0;padding:0;border-width:0}"),
            (Origin::Author, css),
        ])
        .unwrap()
    }

    struct Laid {
        doc: td_html::document::Document,
        out: Layout,
    }

    impl Laid {
        fn new(html: &str, css: &str) -> Self {
            Self::window(html, css, None)
        }
        fn window(html: &str, css: &str, window: Option<core::ops::Range<f64>>) -> Self {
            let doc = td_html::document::parse(html).unwrap();
            let out = {
                let styled =
                    StyledDocument::new(&doc, &sheets(css), html.len(), Limits::default()).unwrap();
                let request = Request {
                    window,
                    ..Request::new(800.0, 600.0)
                };
                layout(&styled, &mut Metrics, &request).unwrap()
            };
            Self { doc, out }
        }
        fn border(&self, id: &str) -> Rect {
            self.out
                .boxes
                .iter()
                .find(|g| {
                    g.pseudo.is_none()
                        && self
                            .doc
                            .node(g.node)
                            .and_then(|n| n.element())
                            .and_then(|e| e.attribute("id"))
                            == Some(id)
                })
                .unwrap_or_else(|| panic!("no box {id}"))
                .border
        }
        fn rect(&self, id: &str) -> (f64, f64, f64, f64) {
            let r = self.border(id);
            (r.x, r.y, r.width, r.height)
        }
        /// Each line's top, its first fragment's x and its text.
        fn lines(&self) -> Vec<(f64, f64, String)> {
            self.out
                .lines
                .iter()
                .map(|line| {
                    let text = line
                        .fragments
                        .iter()
                        .map(|f| {
                            let node = self.doc.node(f.node).and_then(|n| n.text()).unwrap();
                            node[f.range.clone()].to_string()
                        })
                        .collect::<String>();
                    let x = line.fragments.first().map_or(f64::NAN, |f| f.x);
                    (line.y, x, text)
                })
                .collect()
        }
    }

    fn line(y: f64, x: f64, text: &str) -> (f64, f64, String) {
        (y, x, text.to_string())
    }

    /// A badge at its relative parent's corner, out of flow: its parent's
    /// height and its siblings' places are as without it.
    #[test]
    fn a_badge_sits_on_its_relative_parents_corner() {
        let laid = Laid::new(
            "<div id=b>x<span id=s></span></div><p id=after>z</p>",
            "#b{position:relative;width:100px;height:40px;margin-left:50px} \
             #s{position:absolute;top:-4px;right:-4px;width:10px;height:10px}",
        );
        assert_eq!(laid.rect("s"), (144.0, -4.0, 10.0, 10.0));
        assert_eq!(laid.rect("after"), (0.0, 40.0, 800.0, 20.0));
        // Its static position was never read: the same with `left` set.
        let laid = Laid::new(
            "<div id=b>x<span id=s></span></div>",
            "#b{position:relative;width:100px;height:40px;margin-left:50px} \
             #s{position:absolute;top:-4px;left:-4px;right:-4px;width:10px;height:10px}",
        );
        assert_eq!(laid.rect("s"), (46.0, -4.0, 10.0, 10.0));
    }

    /// A fixed modal with every inset 0 and auto margins is centred in
    /// the viewport (CSS 2.2 §10.3.7, §10.6.4).
    #[test]
    fn a_fixed_modal_is_centred_by_its_auto_margins() {
        let laid = Laid::new(
            "<p>a</p><div id=r><div id=m>hi</div></div>",
            "#r{position:relative;margin:30px} \
             #m{position:fixed;inset:0;margin:auto;width:200px;height:100px}",
        );
        assert_eq!(laid.rect("m"), (300.0, 250.0, 200.0, 100.0));
        assert!(laid.lines().contains(&line(250.0, 300.0, "hi")));
        // One margin auto takes what is left; neither, the right and
        // bottom insets are ignored.
        let laid = Laid::new(
            "<div id=m></div>",
            "#m{position:fixed;inset:0;margin:10px auto auto 10px;width:200px;height:100px}",
        );
        assert_eq!(laid.rect("m"), (10.0, 10.0, 200.0, 100.0));
        let laid = Laid::new(
            "<div id=m></div>",
            "#m{position:fixed;inset:0;margin:auto 0 auto auto;width:200px;height:100px}",
        );
        assert_eq!(laid.rect("m"), (600.0, 250.0, 200.0, 100.0));
        // Negative room puts the left margin at 0.
        let laid = Laid::new(
            "<div id=m></div>",
            "#m{position:fixed;inset:0;margin:auto;width:1000px;height:100px}",
        );
        assert_eq!(laid.rect("m"), (0.0, 250.0, 1000.0, 100.0));
        // A width or height the insets leave that a bound changes is
        // taken as set, and auto margins centre it (CSS 2.2 §10.4, §10.7).
        let laid = Laid::new(
            "<div id=m></div>",
            "#m{position:fixed;inset:0;margin:auto;max-width:500px;max-height:100px}",
        );
        assert_eq!(laid.rect("m"), (150.0, 250.0, 500.0, 100.0));
        let laid = Laid::new(
            "<div id=m></div>",
            "#m{position:fixed;left:0;right:0;top:0;margin:0 auto;min-width:900px;height:1px}",
        );
        assert_eq!(laid.rect("m"), (0.0, 0.0, 900.0, 1.0));
    }

    /// Both insets about a set height and auto margins centre a box in a
    /// block whose height is known only once it is laid; an item laying
    /// no line in a box that waited moves its marker with it.
    #[test]
    fn auto_margins_and_lineless_markers_wait_for_the_blocks_height() {
        let laid = Laid::new(
            "<div id=d>a<br>b<br>c<br>d<br>e<i id=i></i></div>",
            "#d{position:relative} \
             #i{position:absolute;top:0;bottom:0;height:40px;margin:auto 0;left:0;width:5px}",
        );
        assert_eq!(laid.rect("d"), (0.0, 0.0, 800.0, 100.0));
        assert_eq!(laid.rect("i"), (0.0, 30.0, 5.0, 40.0));
        let laid = Laid::new(
            "<div id=d>menu<ul id=u><li></li></ul></div>",
            "#d{position:relative} #u{position:absolute;top:100%;left:40px}",
        );
        assert_eq!(laid.rect("u").1, 20.0);
        let marker = laid.out.markers.first().unwrap();
        assert_eq!((marker.line, marker.y), (None, 20.0));
    }

    /// A dropdown below its relative parent of auto height: placed once
    /// the parent's height is known, its lines with it, the content after
    /// the parent where it would be without it.
    #[test]
    fn a_dropdown_hangs_below_a_parent_of_auto_height() {
        let laid = Laid::new(
            "<div id=d>menu<ul id=u><li>one<li>two</ul></div><p id=after>after</p>",
            "#d{position:relative;width:200px;margin-left:10px} \
             #u{position:absolute;top:100%;left:0;list-style:none}",
        );
        assert_eq!(laid.rect("d"), (10.0, 0.0, 200.0, 20.0));
        assert_eq!(laid.rect("u"), (10.0, 20.0, 24.0, 40.0));
        assert_eq!(laid.rect("after"), (0.0, 20.0, 800.0, 20.0));
        assert_eq!(
            laid.lines(),
            [
                line(0.0, 10.0, "menu"),
                line(20.0, 10.0, "one"),
                line(40.0, 10.0, "two"),
                line(20.0, 0.0, "after"),
            ]
        );
        // So below one taller than its first line, and above it with
        // `bottom: 100%`.
        let laid = Laid::new(
            "<div id=d>a<br>b<br>c<i id=i>x</i></div>",
            "#d{position:relative} #i{position:absolute;bottom:100%;left:16px}",
        );
        assert_eq!(laid.rect("i"), (16.0, -20.0, 8.0, 20.0));
        assert!(laid.lines().contains(&line(-20.0, 16.0, "x")));
        // A bottom of no percentage waits as well.
        let laid = Laid::new(
            "<div id=d>a<br>b<i id=i></i></div>",
            "#d{position:relative} \
             #i{position:absolute;bottom:0;right:0;width:10px;height:10px}",
        );
        assert_eq!(laid.rect("i"), (790.0, 30.0, 10.0, 10.0));
    }

    /// Both insets about an auto height stretch the box over its block
    /// once that block's height is known; a percentage height is of it.
    #[test]
    fn insets_and_percentages_wait_for_the_blocks_height() {
        let laid = Laid::new(
            "<div id=c>a<br>b<span id=o></span><span id=h></span></div>",
            "#c{position:relative;padding:5px} \
             #o{position:absolute;inset:0} \
             #h{position:absolute;top:0;left:0;height:50%;width:1px}",
        );
        assert_eq!(laid.rect("c"), (0.0, 0.0, 800.0, 50.0));
        assert_eq!(laid.rect("o"), (0.0, 0.0, 800.0, 50.0));
        assert_eq!(laid.rect("h"), (0.0, 0.0, 1.0, 25.0));
        // A block of definite height places them as they are laid.
        let laid = Laid::new(
            "<div id=c><span id=o></span></div>",
            "#c{position:relative;height:30px} #o{position:absolute;top:10px;bottom:5px;left:0}",
        );
        assert_eq!(laid.rect("o"), (0.0, 10.0, 0.0, 15.0));
    }

    /// With every inset auto a box takes its static position: where it
    /// was met in its line, which goes on as if it were not there, its
    /// lines after that line; between blocks, where the next would start.
    #[test]
    fn auto_insets_take_the_static_position() {
        let laid = Laid::new(
            "<p>abc<span id=s>Z</span>def</p><div id=d></div><p>g</p>",
            "#s{position:absolute} #d{position:absolute;width:5px;height:5px}",
        );
        assert_eq!(laid.rect("s"), (24.0, 0.0, 8.0, 20.0));
        assert_eq!(laid.rect("d"), (0.0, 20.0, 5.0, 5.0));
        assert_eq!(
            laid.lines(),
            [
                line(0.0, 0.0, "abcdef"),
                line(0.0, 24.0, "Z"),
                line(20.0, 0.0, "g")
            ]
        );
        // Where its block's relative offset moves the line.
        let laid = Laid::new(
            "<div id=r>ab<span id=s>Z</span></div>",
            "#r{position:relative;left:10px;top:5px} #s{position:absolute}",
        );
        assert_eq!(laid.rect("s"), (26.0, 5.0, 8.0, 20.0));
        // Only the top auto: the static position's top, the left set.
        let laid = Laid::new(
            "<p>ab</p><p>c<b id=s>Z</b></p>",
            "#s{position:absolute;left:100px}",
        );
        assert_eq!(laid.rect("s"), (100.0, 20.0, 8.0, 20.0));
    }

    /// The containing block is the nearest positioned block ancestor's
    /// padding box, where its relative offset puts it, else the initial
    /// containing block; a positioned inline's is the block holding it.
    #[test]
    fn the_containing_block_is_the_nearest_positioned_ancestors() {
        let laid = Laid::new(
            "<div id=r><div><i id=i></i></div></div>",
            "#r{position:relative;left:10px;top:5px;width:100px;height:50px;\
               border:3px solid;padding:2px;margin-left:7px} \
             #i{position:absolute;left:0;top:0;width:5px;height:5px}",
        );
        assert_eq!(laid.rect("i"), (20.0, 8.0, 5.0, 5.0));
        let laid = Laid::new(
            "<div id=s><b id=b></b></div>",
            "#s{margin-left:100px;margin-top:9px} \
             #b{position:absolute;top:10px;left:20px;width:5px;height:5px}",
        );
        assert_eq!(laid.rect("b"), (20.0, 10.0, 5.0, 5.0));
        // Fixed is the viewport's whatever its ancestors.
        let laid = Laid::new(
            "<div id=r><b id=b></b></div>",
            "#r{position:relative;margin:40px} \
             #b{position:fixed;bottom:0;right:0;width:5px;height:5px}",
        );
        assert_eq!(laid.rect("b"), (795.0, 595.0, 5.0, 5.0));
        let laid = Laid::new(
            "<div id=d><span id=p>ab<b id=x></b></span></div>",
            "#d{margin-left:40px;width:200px} #p{position:relative} \
             #x{position:absolute;right:0;top:0;width:4px;height:4px}",
        );
        assert_eq!(laid.rect("x"), (236.0, 0.0, 4.0, 4.0));
        // Sticky establishes one too, and is laid where static would be.
        let laid = Laid::new(
            "<p>a</p><div id=s><b id=b></b></div>",
            "#s{position:sticky;top:30px;height:10px} \
             #b{position:absolute;top:0;left:0;width:5px;height:5px}",
        );
        assert_eq!(laid.rect("s"), (0.0, 20.0, 800.0, 10.0));
        assert_eq!(laid.rect("b"), (0.0, 20.0, 5.0, 5.0));
    }

    /// An auto width is shrink-to-fit in the room the insets leave, or
    /// fills what both leave; min and max widths hold.
    #[test]
    fn widths_shrink_to_fit_or_fill_between_the_insets() {
        let laid = Laid::new(
            "<div id=s>hello world</div><div id=n>hello world</div>\
             <div id=f></div><div id=m></div>",
            "#s{position:absolute;left:0;top:0} \
             #n{position:absolute;left:760px;top:40px} \
             #f{position:absolute;left:10px;right:30px;top:60px;padding:0 5px} \
             #m{position:absolute;left:0;right:0;top:80px;max-width:300px;min-height:3px}",
        );
        assert_eq!(laid.rect("s"), (0.0, 0.0, 88.0, 20.0));
        // 40 px of room: its widest word, wrapped.
        assert_eq!(laid.rect("n"), (760.0, 40.0, 40.0, 40.0));
        assert_eq!(laid.rect("f"), (10.0, 60.0, 760.0, 0.0));
        assert_eq!(laid.rect("m"), (0.0, 80.0, 300.0, 3.0));
    }

    /// A flex container's absolutely positioned child is no item: the
    /// items are laid as without it, and it is placed in the container.
    #[test]
    fn a_flex_containers_absolute_child_is_no_item() {
        let laid = Laid::new(
            "<div id=f><div id=a>A</div><div id=x></div><div id=c>C</div></div>",
            "#f{display:flex;position:relative;width:300px;height:50px;gap:10px} \
             #a,#c{width:100px} \
             #x{position:absolute;top:0;right:0;width:20px;height:20px}",
        );
        assert_eq!(laid.rect("a"), (0.0, 0.0, 100.0, 50.0));
        assert_eq!(laid.rect("c"), (110.0, 0.0, 100.0, 50.0));
        assert_eq!(laid.rect("x"), (280.0, 0.0, 20.0, 20.0));
        // Its static position is the content box's start.
        let laid = Laid::new(
            "<div id=g><div>A</div><div id=x></div></div>",
            "#g{display:grid;padding:4px} #x{position:absolute;width:2px;height:2px}",
        );
        assert_eq!(laid.rect("x"), (4.0, 4.0, 2.0, 2.0));
        assert_eq!(laid.rect("g"), (0.0, 0.0, 800.0, 28.0));
        // A stretched item laid again at its height lays what waited in
        // it for its container's height again, once.
        let laid = Laid::new(
            "<div id=f><div id=tall></div>\
             <div id=item><div id=half></div><i id=i>x</i></div></div>",
            "#f{display:flex;position:relative} #tall{width:10px;height:100px} \
             #item{width:100px} #half{height:50%} \
             #i{position:absolute;top:100%;left:0}",
        );
        assert_eq!(laid.rect("half"), (10.0, 0.0, 100.0, 50.0));
        assert_eq!(laid.rect("f"), (0.0, 0.0, 800.0, 100.0));
        assert_eq!(laid.rect("i"), (0.0, 100.0, 8.0, 20.0));
        assert_eq!(
            laid.out
                .boxes
                .iter()
                .filter(|g| g.border.width == 8.0)
                .count(),
            1
        );
    }

    /// An absolutely positioned pseudo-element is laid as any such box,
    /// its text with it.
    #[test]
    fn an_absolute_pseudo_element_is_laid_out_of_flow() {
        let doc = td_html::document::parse("<a id=a>Inbox</a>").unwrap();
        let css = "#a{position:relative;display:inline-block} \
                   #a::after{content:'3';position:absolute;top:-4px;right:-4px}";
        let styled = StyledDocument::new(&doc, &sheets(css), 18, Limits::default()).unwrap();
        let out = layout(&styled, &mut Metrics, &Request::new(800.0, 600.0)).unwrap();
        let after = out.boxes.iter().find(|g| g.pseudo.is_some()).unwrap();
        assert_eq!(
            (after.border.x, after.border.y, after.border.width),
            (36.0, -4.0, 8.0)
        );
        let lines: Vec<_> = out.lines.iter().map(|l| (l.y, l.width)).collect();
        assert_eq!(lines, [(0.0, 40.0), (0.0, 40.0), (-4.0, 8.0)]);
    }

    /// A window keeps what the whole layout keeps meeting it, lines an
    /// absolutely positioned box moved into it included.
    #[test]
    fn a_window_keeps_the_lines_moved_into_it() {
        let html = "<div id=d>menu<ul id=u><li>one<li>two</ul></div>\
                    <p>a</p><p>b</p><p>c</p><p>d</p>";
        let css = "#d{position:relative} #u{position:absolute;top:100%;list-style:none}";
        let whole = Laid::new(html, css);
        for window in [0.0..20.0, 20.0..41.0, 35.0..90.0, 100.0..200.0] {
            let part = Laid::window(html, css, Some(window.clone()));
            let filtered: Vec<_> = whole
                .lines()
                .into_iter()
                .filter(|(y, _, _)| *y + 20.0 > window.start && *y < window.end)
                .collect();
            assert_eq!(part.lines(), filtered, "{window:?}");
        }
    }

    /// An absolutely positioned box adds nothing to its parent's auto
    /// height, nor to the widths its parent shrinks to, but its own
    /// overflow counts toward the layout's.
    #[test]
    fn out_of_flow_boxes_size_nothing_around_them() {
        let laid = Laid::new(
            "<div id=p>x<div id=a>wide wide wide</div></div><div id=s>ab<i id=b>long long</i></div>",
            "#a{position:absolute;top:700px;height:500px} \
             #s{float:left} #b{position:absolute}",
        );
        assert_eq!(laid.rect("p"), (0.0, 0.0, 800.0, 20.0));
        assert_eq!(laid.rect("s"), (0.0, 20.0, 16.0, 20.0));
        assert_eq!(laid.out.overflow.height, 1200.0);
        // Nor to a flex row's.
        let laid = Laid::new(
            "<div id=s><div id=f><div>ab</div><div id=w></div></div></div>",
            "#s{float:left} #f{display:flex} #w{position:absolute;width:300px;height:1px}",
        );
        assert_eq!(laid.rect("s"), (0.0, 0.0, 16.0, 20.0));
        // It holds its own floats: none shortens a line outside it.
        let laid = Laid::new(
            "<div id=a><div id=f></div></div><p>text</p>",
            "#a{position:absolute;top:100px;left:0;width:200px} \
             #f{float:left;width:50px;height:50px}",
        );
        assert_eq!(laid.rect("f"), (0.0, 100.0, 50.0, 50.0));
        assert_eq!(laid.lines(), [line(0.0, 0.0, "text")]);
    }
}
