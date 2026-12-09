//! `::before` and `::after` boxes laid (DESIGN.md, "Generated
//! content"). Each scalar advances 8 px and a 16 px line is 20 px tall,
//! so offsets are worked by hand.
#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]
// Wrapped so the allocation guard reads it as test code.
#[cfg(test)]
mod cases {
    use crate::block::*;
    use crate::inline::{replay, FontLine, FontMetrics, TextFragment};
    use crate::{BoxKind, Error, Limits, StyledDocument};
    use td_css::selectors::PseudoElement;
    use td_css::ComputedStyle;
    use td_css::{Origin, StyleSet, HTML_UA_CSS};
    use td_html::document::Document;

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

    fn cascade<'d>(doc: &'d Document, css: &str, limits: Limits) -> StyledDocument<'d> {
        StyledDocument::new(doc, &sheets(css), 0, limits).unwrap()
    }

    /// Each line's text, generated text in brackets.
    fn texts(styled: &StyledDocument<'_>, out: &Layout) -> Vec<String> {
        out.lines
            .iter()
            .map(|l| {
                l.fragments
                    .iter()
                    .map(|f| {
                        let text = styled.fragment_text(f).unwrap();
                        if f.generated {
                            format!("[{text}]")
                        } else {
                            text.to_string()
                        }
                    })
                    .collect()
            })
            .collect()
    }

    fn lay(html: &str, css: &str, width: f64) -> Vec<String> {
        let doc = td_html::document::parse(html).unwrap();
        let styled = cascade(&doc, css, Limits::default());
        let out = layout(&styled, &mut Metrics, &Request::new(width, 600.0)).unwrap();
        texts(&styled, &out)
    }

    /// The border box of the element of this id, its geometry the last
    /// naming it in postorder, or, with `pseudo`, of its first block
    /// pseudo-element, the first naming it.
    fn border(doc: &Document, out: &Layout, id: &str, pseudo: bool) -> (f64, f64, f64, f64) {
        let mut found = out.boxes.iter().filter(|g| {
            doc.node(g.node)
                .and_then(|n| n.element())
                .and_then(|e| e.attribute("id"))
                == Some(id)
        });
        let g = if pseudo {
            found.next()
        } else {
            found.next_back()
        }
        .unwrap_or_else(|| panic!("no box {id}"));
        let b = g.border;
        (b.x, b.y, b.width, b.height)
    }

    /// `::before` text leads its element's content and `::after` text
    /// ends it, laid as text in the pseudo-element's own style, its
    /// fragments generated and naming the element; the boxes are the
    /// element's first and last children.
    #[test]
    fn before_and_after_text_lead_and_end_their_element() {
        let html = "<p id=p>b<em>e</em></p>";
        let css = "p::before{content:'a';color:red} p:after{content:'c' 'd'}";
        let doc = td_html::document::parse(html).unwrap();
        let styled = cascade(&doc, css, Limits::default());
        let out = layout(&styled, &mut Metrics, &Request::new(400.0, 600.0)).unwrap();
        assert_eq!(texts(&styled, &out), ["[a]be[cd]"]);
        let line = &out.lines[0];
        let xs: Vec<(f64, f64)> = line.fragments.iter().map(|f| (f.x, f.width)).collect();
        assert_eq!(xs, [(0.0, 8.0), (8.0, 8.0), (16.0, 8.0), (24.0, 16.0)]);
        let p = doc
            .node(line.fragments[1].node)
            .and_then(|n| n.parent())
            .unwrap();
        assert!(line.fragments[0].generated && line.fragments[0].node == p);
        assert!(!line.fragments[1].generated);
        // In the pseudo-element's style, not the `p`'s.
        let red = styled.style(line.fragments[0].style).unwrap().color();
        assert_eq!((red.red, red.green), (255, 0));
        assert_ne!(line.fragments[0].style, line.fragments[3].style);
        // The boxes: the `p`'s first child the ::before, its last the
        // ::after, each an inline box holding its generated text.
        let boxes = styled.boxes();
        let at = boxes
            .iter()
            .position(|b| b.node == p && b.pseudo.is_none())
            .unwrap();
        let children = |id: Option<crate::BoxId>| {
            let mut out = Vec::new();
            let mut next = id;
            while let Some(c) = next {
                let b = &boxes[c.index()];
                out.push((b.kind, b.pseudo));
                next = b.next_sibling;
            }
            out
        };
        assert_eq!(
            children(boxes[at].first_child),
            [
                (BoxKind::Inline, Some(PseudoElement::Before)),
                (BoxKind::Text, None),
                (BoxKind::Inline, None),
                (BoxKind::Inline, Some(PseudoElement::After)),
            ]
        );
        let before = boxes[at].first_child.unwrap();
        assert_eq!(
            children(boxes[before.index()].first_child),
            [(BoxKind::Generated, Some(PseudoElement::Before))]
        );
        let leaf = boxes[before.index()].first_child.unwrap();
        assert_eq!(styled.generated_text(leaf), Some((0, "a")));
        assert_eq!(styled.generated_text(before), None);
        assert_eq!(styled.generated_box(&line.fragments[0]), Some(leaf));
        assert_eq!(styled.generated_box(&line.fragments[1]), None);
        let after = styled.generated_box(&line.fragments[3]).unwrap();
        assert_eq!(styled.generated_text(after), Some((1, "cd")));
        // Replayed from the generated text, as a painter does.
        let mut shown = String::new();
        let block = boxes[at].style;
        replay(&styled, &mut Metrics, &line.fragments[3], block, |r| {
            shown.push(r.shown)
        })
        .unwrap();
        assert_eq!(shown, "cd");
        // The flag and the pseudo-element ride in padding: no charge moves.
        assert_eq!(core::mem::size_of::<TextFragment>(), 48);
        assert_eq!(core::mem::size_of::<crate::BoxNode>(), 64);
        assert_eq!(core::mem::size_of::<BoxGeometry>(), 176);
    }

    /// An empty element's `::before` and `::after`, alike in style and
    /// adjoining in the generated text, stay two fragments, each its own
    /// box's, and a block one's geometry says which pseudo-element it is.
    #[test]
    fn each_generated_box_lays_fragments_of_its_own() {
        let html = "<p id=p></p><div id=d>x</div>";
        let css = "p::before,p::after{content:'a'} #d::after{content:'z';display:block}";
        let doc = td_html::document::parse(html).unwrap();
        let styled = cascade(&doc, css, Limits::default());
        let out = layout(&styled, &mut Metrics, &Request::new(400.0, 600.0)).unwrap();
        let fragments = &out.lines[0].fragments;
        assert_eq!(fragments.len(), 2);
        assert_eq!(fragments[0].style, fragments[1].style);
        assert_ne!(
            styled.generated_box(&fragments[0]),
            styled.generated_box(&fragments[1])
        );
        let pseudo: Vec<_> = out.boxes.iter().filter_map(|g| g.pseudo).collect();
        assert_eq!(pseudo, [PseudoElement::After]);
        // The root's pseudo-elements float and lie in lines as any box's,
        // though they name the root.
        let doc = td_html::document::parse("<p>x</p>").unwrap();
        let css = "html::before{content:'f';float:left} \
                   html::after{content:'i';display:inline-block}";
        let styled = cascade(&doc, css, Limits::default());
        let out = layout(&styled, &mut Metrics, &Request::new(400.0, 600.0)).unwrap();
        let of = |which| out.boxes.iter().find(|g| g.pseudo == Some(which)).unwrap();
        assert!(styled.is_float(of(PseudoElement::Before)));
        assert!(styled.is_inline_block(of(PseudoElement::After)));
        let root = out.boxes.last().unwrap();
        assert!(!styled.is_float(root) && !styled.is_inline_block(root));
    }

    /// Generated text wraps and collapses white space as the text around
    /// it does, on either side of its edges.
    #[test]
    fn generated_text_wraps_and_collapses_as_text() {
        assert_eq!(
            lay("<p>x</p>", "p::before{content:'aa  bb cc '}", 48.0),
            ["[aa ][bb]", "[cc ]x"]
        );
        // A space at the line's start is dropped, one between collapses.
        assert_eq!(
            lay(
                "<p> x </p>",
                "p::before{content:' a '} p::after{content:' b'}",
                400.0
            ),
            ["[a ]x [b]"]
        );
        assert_eq!(
            lay(
                "<p>x</p>",
                "p::after{content:'a\\A  b';white-space:pre}",
                400.0
            ),
            ["x[a]", "[ b]"]
        );
    }

    /// `attr()` shows its element's attribute, nothing for one it lacks;
    /// the quotes nest in tree order, double outside and single within,
    /// and the user-agent sheet quotes a `q`.
    #[test]
    fn attributes_and_quotes_are_generated() {
        assert_eq!(
            lay(
                "<p><a href=/x title=T>a</a><a>b</a></p>",
                "a::after{content:' (' attr(href) attr(TITLE) ')'}",
                400.0
            ),
            ["a[ (/xT)]b[ ()]"]
        );
        assert_eq!(
            lay("<p><q>a <q>b <q>c</q></q></q> d", "", 400.0),
            ["[\u{201c}]a [\u{2018}]b [\u{2018}]c[\u{2019}][\u{2019}][\u{201d}] d"]
        );
        // A close quote at depth 0 shows nothing; `no-open-quote` steps
        // the depth unseen, so a later close quote shows.
        assert_eq!(
            lay(
                "<p><i>x</i><b>y</b>",
                "i::before{content:close-quote 'c'} b::before{content:no-open-quote} \
                 b::after{content:close-quote}",
                400.0
            ),
            ["[c]xy[\u{201d}]"]
        );
        assert_eq!(
            lay(
                "<p><i>x</i><b>y</b>",
                "i::before{content:open-quote} i::after{content:no-close-quote} \
                 b::after{content:close-quote}",
                400.0
            ),
            ["[\u{201c}]xy"]
        );
        // An open quote in a pseudo-element left ungenerated steps nothing;
        // one laid out of flow does, its line before the line it was met
        // at the start of.
        assert_eq!(
            lay(
                "<p><i>x</i><b>y</b>",
                "i::before{content:open-quote;display:none} \
                 b::after{content:close-quote 'e'}",
                400.0
            ),
            ["xy[e]"]
        );
        assert_eq!(
            lay(
                "<p><i>x</i><b>y</b>",
                "i::before{content:open-quote;position:absolute} \
                 b::after{content:close-quote 'e'}",
                400.0
            ),
            ["[\u{201c}]", "xy[\u{201d}e]"]
        );
    }

    /// `none`, `normal`, the empty string and `display: none` generate no
    /// text, and nothing at all but the empty string's box; nor does a
    /// replaced element or a break have pseudo-elements.
    #[test]
    fn some_contents_and_elements_generate_nothing() {
        let count = |html: &str, css: &str| {
            let doc = td_html::document::parse(html).unwrap();
            let styled = cascade(&doc, css, Limits::default());
            let pseudo = styled.boxes().iter().filter(|b| b.pseudo.is_some());
            pseudo.map(|b| b.kind).collect::<Vec<_>>()
        };
        for css in [
            "p::before{content:none}",
            "p::before{content:normal}",
            "p::before{color:red}",
            "p::before{content:'a';display:none}",
            "p{content:'a'}",
        ] {
            assert_eq!(count("<p>x</p>", css), [], "{css}");
        }
        assert_eq!(
            count("<p>x</p>", "p::before{content:''}"),
            [BoxKind::Inline]
        );
        // Relatively positioned, it is laid in flow as any box is;
        // absolutely or fixed, out of flow, blockified, as any box is.
        assert_eq!(
            count("<p>x</p>", "p::before{content:'';position:relative}"),
            [BoxKind::Inline]
        );
        for css in [
            "p::before{content:'a';position:absolute}",
            "p::after{content:'a';position:fixed}",
        ] {
            assert_eq!(
                count("<p>x</p>", css),
                [BoxKind::Block, BoxKind::Generated],
                "{css}"
            );
        }
        assert_eq!(
            count(
                "<p><img src=a><br><input><select></select><textarea></textarea></p>",
                "img::before,br::before,input::after,select::before,textarea::after\
                 {content:'a'}"
            ),
            []
        );
        // Nor an element browsers replace by what it embeds.
        assert_eq!(
            count(
                "<p><iframe></iframe><object>o</object><embed><video>v</video><audio>a</audio><canvas>c</canvas>",
                "iframe::before,object::before,embed::after,video::before,audio::after,\
                 canvas::before{content:'a'}"
            ),
            []
        );
        // Not even inside a select, nor in a subtree display: none hides.
        assert_eq!(
            count(
                "<select><option>o</select><div style=display:none><p>x</div>",
                "option::before,p::before{content:'a'}"
            ),
            []
        );
        // A replaced element's pseudo-elements are not even cascaded.
        let work = |css: &str| {
            let doc = td_html::document::parse("<p><img src=a><br><input></p>").unwrap();
            cascade(&doc, css, Limits::default()).cascade_work()
        };
        let none = work("");
        let replaced = work("img::before,br::before,input::after{color:red}");
        assert_eq!(replaced.elements, none.elements);
        // Tree order is not node order where HTML's parser foster-parents
        // content out of a table: each pseudo-element is still found.
        assert_eq!(
            count(
                "<table><tr><td>a</td></tr><b>x</b></table>",
                "table::before,b::before{content:'g'}"
            ),
            [
                BoxKind::Inline,
                BoxKind::Generated,
                BoxKind::Inline,
                BoxKind::Generated
            ]
        );
    }

    /// A block `::before` lays its own line with its own margins, and a
    /// clearfix `::after`, an empty block that clears, holds its
    /// element's floats, in a block or a table.
    #[test]
    fn block_pseudo_elements_are_laid_as_blocks_and_clear() {
        let html = "<div id=d>x</div>";
        let css = "#d::before{content:'ab';display:block;margin-left:10px;height:30px}";
        let doc = td_html::document::parse(html).unwrap();
        let styled = cascade(&doc, css, Limits::default());
        let out = layout(&styled, &mut Metrics, &Request::new(400.0, 600.0)).unwrap();
        assert_eq!(texts(&styled, &out), ["[ab]", "x"]);
        assert_eq!(out.lines[0].fragments[0].x, 10.0);
        assert_eq!(out.lines[1].y, 30.0);
        // The pseudo-element's geometry names its element, in its style.
        assert_eq!(border(&doc, &out, "d", true), (10.0, 0.0, 390.0, 30.0));
        assert_eq!(border(&doc, &out, "d", false), (0.0, 0.0, 400.0, 50.0));
        let floated = "<div id=c><p style=float:left;height:50px>f</p></div><p>next</p>";
        for (clearfix, height) in [
            ("", 0.0),
            ("#c::after{content:'';display:block;clear:both}", 50.0),
            ("#c::after{content:'';display:table;clear:both}", 50.0),
            ("#c::after{content:'';clear:both}", 0.0),
        ] {
            let doc = td_html::document::parse(floated).unwrap();
            let styled = cascade(&doc, clearfix, Limits::default());
            let out = layout(&styled, &mut Metrics, &Request::new(400.0, 600.0)).unwrap();
            assert_eq!(border(&doc, &out, "c", false).3, height, "{clearfix}");
        }
    }

    /// A float shrinks to fit its generated text, and a flex container's
    /// pseudo-elements are its items, blockified.
    #[test]
    fn generated_text_sizes_floats_and_flex_items() {
        let html = "<div id=f>x</div><div id=g>y</div>";
        let css = "#f{float:left} #f::before{content:'abc'} \
                   #g{display:flex;clear:both} #g::before{content:'ab'} #g::after{content:'c';flex:1}";
        let doc = td_html::document::parse(html).unwrap();
        let styled = cascade(&doc, css, Limits::default());
        let out = layout(&styled, &mut Metrics, &Request::new(400.0, 600.0)).unwrap();
        assert_eq!(border(&doc, &out, "f", false).2, 32.0);
        let items: Vec<(f64, f64)> = out
            .boxes
            .iter()
            .filter(|g| {
                styled.style(g.style).is_some_and(|s| {
                    matches!(
                        s.get(td_css::Property::Content),
                        Some(td_css::ComputedValue::Content(_))
                    )
                })
            })
            .map(|g| (g.border.x, g.border.width))
            .collect();
        // `ab` 16 px wide; `y`, anonymous, 8 px; `c` grown to the rest.
        assert_eq!(items, [(0.0, 16.0), (24.0, 376.0)]);
    }

    /// A pseudo-element whose display is `list-item` is never numbered and
    /// draws no marker, and one in a list item's first line leaves the
    /// item's own marker its own.
    #[test]
    fn a_list_item_pseudo_element_has_no_marker() {
        let html = "<ol><li>x</li></ol>";
        let css = "li::before{content:'a';display:list-item}";
        let doc = td_html::document::parse(html).unwrap();
        let styled = cascade(&doc, css, Limits::default());
        assert_eq!(styled.list_item_count(), 1);
        let out = layout(&styled, &mut Metrics, &Request::new(400.0, 600.0)).unwrap();
        assert_eq!(out.markers.len(), 1);
        assert_eq!(out.markers[0].ordinal, 1);
        assert_eq!(texts(&styled, &out), ["[a]", "x"]);
    }

    /// Generated boxes count toward MAX_BOXES and MAX_DEPTH, their text
    /// toward the styled document's charge, and each pseudo-element's
    /// cascade toward the cascade's work: a probe that finds no rule its
    /// match work alone.
    #[test]
    fn generated_boxes_and_text_are_charged_and_bounded() {
        let html = "<p>x</p><p>y</p><p>z</p>";
        let doc = td_html::document::parse(html).unwrap();
        let build = |css: &str, limits: Limits| StyledDocument::new(&doc, &sheets(css), 0, limits);
        let plain = build("", Limits::default()).unwrap();
        let boxes = plain.boxes().len();
        let css = "p::before{content:'abc'} p::after{content:''}";
        let laid = build(css, Limits::default()).unwrap();
        assert_eq!(laid.boxes().len(), boxes + 9);
        let tight = Limits {
            boxes: boxes + 8,
            ..Limits::default()
        };
        assert_eq!(build(css, tight).err(), Some(Error::Limit("MAX_BOXES")));
        assert!(build(
            css,
            Limits {
                boxes: boxes + 9,
                ..Limits::default()
            }
        )
        .is_ok());
        // html, body, p, its pseudo-element and its text: five deep.
        let deep = |depth| Limits {
            depth,
            ..Limits::default()
        };
        assert!(build("", deep(4)).is_ok());
        assert_eq!(build(css, deep(4)).err(), Some(Error::Limit("MAX_DEPTH")));
        assert!(build(css, deep(5)).is_ok());
        // Text is charged as it grows, past what the boxes alone cost.
        let long = "w".repeat(4000);
        let heavy = build(&format!("p::before{{content:'{long}'}}"), Limits::default()).unwrap();
        let light = build("p::before{content:'w'}", Limits::default()).unwrap();
        assert!(heavy.charges().styled >= light.charges().styled + 2 * 3 * 4000);
        let need = heavy.charges().construction();
        let capped = |bytes| Limits {
            bytes,
            ..Limits::default()
        };
        let css = format!("p::before{{content:'{long}'}}");
        assert!(build(&css, capped(need)).is_ok());
        assert_eq!(
            build(&css, capped(need - 1)).err(),
            Some(Error::Limit("MAX_PAGE_BYTES"))
        );
        // Each probe costs its match work; a cascaded pseudo-element, an
        // element's unit and its own.
        let none = plain.cascade_work();
        let probed = build("q::before{content:'a'}", Limits::default()).unwrap();
        assert_eq!(probed.cascade_work().elements, none.elements);
        assert!(probed.cascade_work().total < none.total + 64);
        // A rule selecting every pseudo-element but declaring no `content`,
        // as a box-sizing reset, is a probe too.
        let reset = build(
            "*,*::before,*::after{box-sizing:border-box}",
            Limits::default(),
        )
        .unwrap();
        assert_eq!(reset.cascade_work().elements, none.elements);
        let cascaded = build("p::before{content:none}", Limits::default()).unwrap();
        assert_eq!(cascaded.cascade_work().elements, none.elements + 3);
        assert!(cascaded.cascade_work().total >= none.total + 3 * 64);
    }

    /// A window keeps a generated fragment with its line, and a cut line
    /// places its cut at the element when generated text passes the
    /// bound, at 0.
    #[test]
    fn windows_and_cuts_keep_generated_text_with_its_line() {
        let html = "<p id=a>x</p><p id=b>y</p>";
        let css = "p::before{content:'g'} #b::after{content:'zzzz';white-space:pre}";
        let doc = td_html::document::parse(html).unwrap();
        let limits = Limits {
            line_scalars: 3,
            ..Limits::default()
        };
        let styled = cascade(&doc, css, limits);
        let mut request = Request::new(400.0, 600.0);
        request.window = Some(20.0..40.0);
        let out = layout(&styled, &mut Metrics, &request).unwrap();
        assert_eq!(texts(&styled, &out), ["[g]y[z]"]);
        assert_eq!(out.cuts.lines, 1);
        let cut = out.cuts.first.unwrap();
        assert_eq!(cut.offset, 0);
        let f: &TextFragment = &out.lines[0].fragments[0];
        assert_eq!(cut.node, f.node);
        assert!(f.generated);
    }
}
