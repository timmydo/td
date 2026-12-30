//! Inline-blocks (DESIGN.md §5, "Inline-blocks"). Each scalar advances
//! 8 px and a 16 px line is 20 px tall with its baseline 15 px down, so
//! widths, tops and baselines are worked by hand.
#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]
// Wrapped so the allocation guard reads it as test code.
#[cfg(test)]
mod cases {
    use crate::block::*;
    use crate::inline::{FontLine, ReplacedFragment};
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
        fn new(html: &str, css: &str, width: f64) -> Self {
            Self::with(html, css, width, Limits::default())
        }
        fn with(html: &str, css: &str, width: f64, limits: Limits) -> Self {
            let doc = td_html::document::parse(html).unwrap();
            let out = {
                let styled = StyledDocument::new(&doc, &sheets(css), html.len(), limits).unwrap();
                layout(&styled, &mut Metrics, &Request::new(width, 600.0)).unwrap()
            };
            Self { doc, out }
        }
        fn id(&self, node: td_html::document::NodeId) -> Option<&str> {
            self.doc
                .node(node)
                .and_then(|n| n.element())
                .and_then(|e| e.attribute("id"))
        }
        fn geometry(&self, id: &str) -> &BoxGeometry {
            self.out
                .boxes
                .iter()
                .find(|g| self.id(g.node) == Some(id))
                .unwrap()
        }
        fn border(&self, id: &str) -> Rect {
            self.geometry(id).border
        }
        /// Each line's top, its first piece's x and its text, an
        /// inline-block's placeholder as `[id]`.
        fn lines(&self) -> Vec<(f64, f64, String)> {
            self.out
                .lines
                .iter()
                .map(|line| {
                    let mut pieces: Vec<(f64, String)> = line
                        .fragments
                        .iter()
                        .map(|f| {
                            let node = self.doc.node(f.node).and_then(|n| n.text()).unwrap();
                            (f.x, node[f.range.clone()].to_string())
                        })
                        .collect();
                    for r in line.replaced.iter().filter(|r| r.atomic) {
                        pieces.push((r.x, format!("[{}]", self.id(r.node).unwrap_or(""))));
                    }
                    pieces.sort_by(|a, b| a.0.total_cmp(&b.0));
                    let x = pieces.first().map_or(f64::NAN, |p| p.0);
                    let text = pieces.into_iter().map(|(_, t)| t).collect::<String>();
                    (line.y, x, text)
                })
                .collect()
        }
        /// The placeholder of the inline-block `id`: its line and its box.
        fn placeholder(&self, id: &str) -> (usize, Rect) {
            for (at, line) in self.out.lines.iter().enumerate() {
                if let Some(r) = line
                    .replaced
                    .iter()
                    .find(|r| r.atomic && self.id(r.node) == Some(id))
                {
                    let rect = Rect {
                        x: r.x,
                        y: r.y,
                        width: r.width,
                        height: r.height,
                    };
                    return (at, rect);
                }
            }
            panic!("no placeholder for {id}");
        }
    }

    fn rect(r: Rect) -> (f64, f64, f64, f64) {
        (r.x, r.y, r.width, r.height)
    }

    fn widths(html: &str, css: &str, width: f64) -> Vec<f64> {
        Laid::new(html, css, width)
            .out
            .lines
            .iter()
            .map(|l| l.width)
            .collect()
    }

    #[test]
    fn line_breaks_no_emergency_in_a_nonwrapping_run() {
        for mode in ["nowrap", "pre"] {
            for property in ["overflow-wrap:anywhere", "word-break:break-word"] {
                for (prefix, next) in [("a ", "!"), ("( ", "a")] {
                    let html =
                        format!("{prefix}<i style='white-space:{mode};{property}'>{next}</i>");
                    assert_eq!(widths(&html, "", 0.), [24.]);
                    let measured = Laid::new(
                        &format!("<span id=b>{html}</span>"),
                        "#b{display:inline-block}",
                        0.,
                    );
                    assert_eq!(measured.border("b").width, 24., "{html}");
                }
            }
        }
    }

    #[test]
    fn line_breaks_disabled_hint_after_space_keeps_punctuation_context() {
        for (prefix, next) in [("a ", "!"), ("( ", "a")] {
            let html = format!("{prefix}<wbr style='white-space:nowrap'>{next}");
            assert_eq!(widths(&html, "", 16.), [24.]);
        }
    }

    #[test]
    fn line_breaks_no_dash_before_a_trailing_hint() {
        for tail in ["<wbr>", "<wbr> ", "<wbr><wbr>", "<wbr>  <wbr>"] {
            let text = format!("ab\u{ad}{tail}");
            assert_eq!(widths(&text, "", 0.), [16.]);
            for width in [0., 800.] {
                let measured = Laid::new(
                    &format!("<span id=b>{text}</span>"),
                    "#b{display:inline-block}",
                    width,
                );
                assert_eq!(measured.border("b").width, 16., "{tail}");
            }
        }
    }

    #[test]
    fn line_breaks_avoid_overwide_dash_before_hint_or_atomic_box() {
        for css in [
            "body{overflow-wrap:break-word}",
            "body{overflow-wrap:anywhere}",
        ] {
            for tail in [
                "<wbr>cd",
                "<img width=16 height=8>",
                "<i style='display:inline-block;width:16px'></i>",
                "<wbr><span style=white-space:nowrap>cd</span>",
            ] {
                let text = format!("ab\u{ad}{tail}");
                assert_eq!(widths(&text, css, 16.), [16., 16.], "{text}");
                assert_eq!(widths(&text, css, 24.), [24., 16.], "{text}");
            }
        }
    }

    #[test]
    fn line_breaks_no_blank_control_lines_or_overwide_dash() {
        for css in [
            "body{overflow-wrap:break-word}",
            "body{overflow-wrap:anywhere}",
        ] {
            for mark in ['\u{ad}', '\u{200b}', '\u{2060}', '\u{feff}'] {
                assert_eq!(widths(&format!("a{mark}b"), css, 0.), [8., 8.], "{mark:?}");
            }
            assert_eq!(widths("ab\u{ad}cd", css, 16.), [16., 16.]);
            assert_eq!(
                widths(
                    "a<span style='letter-spacing:4px'>\u{ad}</span>bc",
                    css,
                    16.
                ),
                // The next glyph fits, but the soft hyphen still wins.
                [8., 16.]
            );
        }
    }

    #[test]
    fn line_breaks_try_a_wider_band_before_an_overwide_dash() {
        for (lead, expected) in [("", vec![(20., 40.)]), ("x ", vec![(0., 8.), (40., 40.)])] {
            let height = if lead.is_empty() { 20 } else { 40 };
            let html = format!(
                "<div style='float:left;width:48px;height:{height}px'></div>{lead}ab\u{ad}cde"
            );
            let laid = Laid::new(&html, "", 64.);
            assert_eq!(
                laid.out
                    .lines
                    .iter()
                    .map(|l| (l.y, l.width))
                    .collect::<Vec<_>>(),
                expected
            );
        }
        let html = "<div style='float:left;width:16px;height:20px'></div>ab\u{ad}cde";
        let laid = Laid::new(html, "", 32.);
        assert_eq!(
            laid.out
                .lines
                .iter()
                .map(|l| (l.y, l.width))
                .collect::<Vec<_>>(),
            [(20., 24.), (40., 24.)]
        );
    }

    #[test]
    fn line_breaks_suppressed_hints_preserve_neighboring_rules() {
        let wbr = "<wbr style='white-space:nowrap'>";
        assert_eq!(widths(&format!("ab\u{ad}{wbr}cd"), "", 24.), [24., 16.]);
        assert_eq!(widths(&format!("日本{wbr}語"), "", 16.), [16., 8.]);
        assert_eq!(
            widths(&format!("ab{wbr}cd"), "body{overflow-wrap:break-word}", 16.),
            [16., 16.]
        );
    }

    #[test]
    fn line_breaks_keep_small_kana_with_their_words() {
        assert_eq!(widths("ちょっと", "body{word-break:keep-all}", 24.), [32.]);
    }

    #[test]
    fn line_breaks_retain_the_last_emergency_before_nowrap_and_clusters() {
        for css in [
            "body{overflow-wrap:anywhere}",
            "body{overflow-wrap:break-word}",
            "body{word-break:break-word}",
        ] {
            assert_eq!(
                widths("aa<span style=white-space:nowrap>a</span>", css, 16.),
                [8., 16.]
            );
            assert_eq!(widths("aa\u{301}", css, 16.), [8., 16.]);
            assert_eq!(widths("a🇯🇵", css, 16.), [8., 16.]);
        }
    }

    #[test]
    fn line_breaks_retain_an_overwide_dash_before_a_narrow_glyph() {
        for css in [
            "body{overflow-wrap:anywhere}",
            "body{overflow-wrap:break-word}",
            "body{word-break:break-word}",
        ] {
            for tail in ["<span style=white-space:nowrap>cd</span>", "cd", "\u{301}d"] {
                let text = format!("ab\u{ad}<span style='letter-spacing:-4px'>i</span>{tail}");
                assert_eq!(widths(&text, css, 20.), [16., 20.], "{css} {text}");
                assert_eq!(widths(&text, css, 24.), [24., 20.], "{css} {text}");
            }
            // A later ordinary opportunity just before a flag wins.
            let text = "ab\u{ad}<span style='letter-spacing:-4px'>i</span>🇯🇵";
            assert_eq!(widths(text, css, 20.), [20., 16.]);
        }
    }

    #[test]
    fn line_breaks_hang_spaces_through_invisible_controls() {
        for mark in ['\u{ad}', '\u{200b}', '\u{2060}', '\u{feff}'] {
            assert_eq!(
                widths(&format!("{mark}a"), "body{overflow-wrap:anywhere}", 0.),
                [8.],
                "{mark:?}"
            );
            assert_eq!(widths(&format!("a {mark}"), "", 8.), [8.], "{mark:?}");
        }
        assert_eq!(widths("\u{200b}a", "", 0.), [8.]);
        assert_eq!(widths("a \u{200b}b", "", 8.), [8., 8.]);
        assert_eq!(
            widths("a( \u{ad}", "body{overflow-wrap:anywhere}", 16.),
            [16.]
        );
    }

    #[test]
    fn line_breaks_count_internal_spaces_before_a_painted_dash() {
        for space in [" ", "<span style=white-space:pre-wrap> </span>"] {
            let text = format!("({space}\u{ad}a");
            let laid = Laid::new(
                &format!("<span id=b>{text}</span>"),
                "#b{display:inline-block}",
                0.,
            );
            assert_eq!(laid.border("b").width, 24.);
            assert_eq!(widths(&text, "", 24.), [24.]);
        }
    }

    #[test]
    fn line_breaks_optional_dash_costs_nothing_at_minimum() {
        for head in ["a\u{ad}", "<span style=white-space:nowrap>a\u{ad}</span>"] {
            for tail in [
                "<wbr>b",
                "<img width=8 height=8>",
                "<span style='display:inline-block;width:8px'></span>",
            ] {
                let text = format!("{head}{tail}");
                let laid = Laid::new(
                    &format!("<span id=b>{text}</span>"),
                    "#b{display:inline-block;overflow-wrap:anywhere}",
                    0.,
                );
                assert_eq!(laid.border("b").width, 8., "{text}");
                assert_eq!(
                    widths(&text, "body{overflow-wrap:anywhere}", 8.),
                    [8., 8.],
                    "{text}"
                );
            }
        }
    }

    fn non_spaces(s: &str) -> impl Iterator<Item = char> + '_ {
        s.chars().filter(|&c| c != ' ')
    }

    #[test]
    fn line_breaks_retain_controls_before_the_first_visible_item() {
        for mark in ['\u{ad}', '\u{200b}'] {
            for text in [
                format!("{mark}bbb"),
                format!("aa {mark}bbb"),
                format!(" {mark}aa"),
                format!("a {mark}"),
                format!("{mark} aa"),
                format!("a {mark} {mark}b"),
            ] {
                for css in ["body{white-space:pre-wrap}", "body{overflow-wrap:anywhere}"] {
                    for room in [0., 16., 80.] {
                        let laid = Laid::new(&text, css, room);
                        let read: String = laid
                            .lines()
                            .iter()
                            .flat_map(|(_, _, s)| non_spaces(s))
                            .collect();
                        assert_eq!(
                            read,
                            non_spaces(&text).collect::<String>(),
                            "{text:?} {css} {room}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn line_breaks_no_phantom_dash_before_the_first_visible_item() {
        for (lead, whole) in [("", 8.), ("a ", 24.)] {
            let text = format!("{lead}<span style='letter-spacing:4px'>\u{ad}</span>a");
            for (room, expected) in [(0., 8.), (800., whole)] {
                let laid = Laid::new(
                    &format!("<span id=b>{text}</span>"),
                    "#b{display:inline-block}",
                    room,
                );
                assert_eq!(laid.border("b").width, expected, "{text} {room}");
            }
        }
    }

    #[test]
    fn line_breaks_keep_leading_spaces_until_the_first_solid_item() {
        for space in ["pre", "pre-wrap"] {
            for item in [
                "<img width=8 height=8>",
                "a",
                "<span style='display:inline-block;width:8px'></span>",
            ] {
                let text = format!("<span style=white-space:{space}> </span>{item}");
                check_intrinsic_flow(&text);
                assert_eq!(
                    widths(&text, "body{overflow-wrap:anywhere}", 8.),
                    [16.],
                    "{text}"
                );
            }
        }
    }

    #[test]
    fn line_breaks_replay_controls_around_hanging_spaces() {
        let pre = "body{white-space:pre-wrap}";
        for (text, css, expected, width) in [
            ("a\n\u{ad}", "", "a\u{ad}", 8.),
            ("a\t\u{200b}", pre, "a\u{200b}", 8.),
            ("\u{200b} \u{ad} !", pre, "\u{200b} \u{ad} !", 24.),
            ("\u{ad}\t\u{200b}a", pre, "\u{ad}\t\u{200b}a", 72.),
        ] {
            let doc = td_html::document::parse(text).unwrap();
            let styled =
                StyledDocument::new(&doc, &sheets(css), text.len(), Limits::default()).unwrap();
            let out = layout(&styled, &mut Mixed, &Request::new(16., 600.)).unwrap();
            assert_eq!(out.lines.len(), 1);
            let line = &out.lines[0];
            let mut shown = String::new();
            for f in &line.fragments {
                crate::inline::replay(&styled, &mut Mixed, f, f.style, |e| shown.push(e.shown))
                    .unwrap();
            }
            assert_eq!(shown, expected);
            assert_eq!(line.width, width);
        }
    }

    #[test]
    fn line_breaks_retaining_an_indent_control_still_respects_the_scalar_cap() {
        let limits = Limits {
            line_scalars: 3,
            ..Limits::default()
        };
        let css = "body{white-space:pre-wrap}";
        let laid = Laid::with("\u{200b} ab", css, 800., limits);
        let lines = laid.lines();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].2, "\u{200b} a");
        assert_eq!(lines[1].2, "b");
        let after = Laid::with("abc\u{200b} a", css, 8., limits);
        assert_eq!(after.out.lines[1].width, 16.);
    }

    struct Mixed;
    impl FontMetrics for Mixed {
        fn line(&mut self, style: &ComputedStyle) -> FontLine {
            Metrics.line(style)
        }
        fn advance(&mut self, _: &ComputedStyle, c: char) -> u32 {
            match c {
                '界' => 16 * 64,
                'i' => 4 * 64,
                _ => 8 * 64,
            }
        }
    }

    fn check_short_sequence(
        styled: &StyledDocument<'_>,
        html: &str,
        css: &str,
        room: f64,
    ) -> usize {
        let doc = styled.document();
        let mut dashes = 0;
        let out = layout(styled, &mut Mixed, &Request::new(room, 600.)).unwrap();
        let root = out
            .boxes
            .iter()
            .find(|b| {
                doc.node(b.node)
                    .and_then(|n| n.element())
                    .and_then(|e| e.attribute("id"))
                    == Some("test")
            })
            .unwrap();
        let mut count = 0;
        let mut widest = 0_f64;
        let mut seen = String::new();
        for line in out.lines.iter().filter(|l| {
            l.block()
                .and_then(|id| styled.box_node(id))
                .is_some_and(|b| b.node == root.node)
        }) {
            count += 1;
            widest = widest.max(line.width);
            assert!(
                line.width <= root.content.width,
                "{html:?} {css} room {room}, line {} > {}",
                line.width,
                root.content.width
            );
            let mut solid = !line.replaced.is_empty();
            let mut ink = line.replaced.iter().map(|r| r.width).sum::<f64>();
            for f in &line.fragments {
                let source = doc.node(f.node).and_then(|n| n.text()).unwrap();
                solid |= source[f.range.clone()]
                    .chars()
                    .any(|c| !matches!(c, ' ' | '\u{ad}' | '\u{200b}'));
                seen.extend(non_spaces(&source[f.range.clone()]));
                crate::inline::replay(styled, &mut Mixed, f, root.style, |e| {
                    let ch = match e.shown {
                        '-' => {
                            dashes += 1;
                            assert_eq!(&source[e.range.clone()], "\u{ad}");
                            assert_eq!(e.range.end, f.range.end);
                            assert_eq!(line.end(), crate::inline::LineEnd::Wrap);
                            assert_eq!(room, 0.);
                            assert_eq!(f.x + f.width, line.width);
                            8
                        }
                        '\u{ad}' | '\u{200b}' => 0,
                        'i' => 4,
                        '界' => 16,
                        _ => 8,
                    };
                    assert_eq!(e.advance, ch * 64);
                    ink += ch as f64;
                })
                .unwrap();
            }
            assert!(
                solid || line.end() == crate::inline::LineEnd::End,
                "break before first solid item in {html:?} {css} {room}"
            );
            assert_eq!(ink, line.width, "{html:?} {css}");
        }
        let original: String = styled
            .boxes()
            .iter()
            .filter(|b| b.kind == BoxKind::Text)
            .filter_map(|b| doc.node(b.node)?.text())
            .flat_map(non_spaces)
            .collect();
        assert_eq!(seen, original, "{html:?} {css} {room}");
        // A required dash can be wider than the entire suffix "i".
        // Intrinsic sizing still reserves it for a possible break.
        if matches!(
            original.strip_suffix("\u{ad}i"),
            Some("a" | "i" | "界" | "!" | "(")
        ) && widest != root.content.width
        {
            assert_eq!(widest + 4., root.content.width, "{html:?} {css} {room}");
        } else {
            assert_eq!(widest, root.content.width, "{html:?} {css} {room}");
        }
        if room > 0. {
            assert!(
                count == 1 || count == 0 && root.content.width == 0.,
                "{html:?} {css}"
            );
        }
        dashes
    }

    #[test]
    fn line_breaks_measure_place_and_replay_short_sequences() {
        const ITEMS: &[&str] = &[
            "a",
            "界",
            "i",
            " ",
            "<span style=white-space:pre-wrap> </span>",
            "\u{ad}",
            "\u{200b}",
            "<wbr>",
            "<wbr style=white-space:nowrap>",
            "<img width=8 height=8>",
            "!",
            "(",
        ];
        let mut styles = Vec::new();
        for wrap in ["normal", "break-word", "anywhere"] {
            for word in ["normal", "break-all", "keep-all", "break-word"] {
                let css =
                    format!("#test{{display:inline-block;overflow-wrap:{wrap};word-break:{word}}}");
                styles.push((css.clone(), sheets(&css)));
            }
        }
        let mut dashes = 0;
        for len in 1..=3 {
            for code in 0..ITEMS.len().pow(len) {
                for change in core::iter::once(None)
                    .chain((0..len).flat_map(|at| ["pre", "nowrap"].map(|mode| Some((at, mode)))))
                {
                    let mut html = String::from("<span id=test>");
                    for at in (0..len).rev() {
                        let item = ITEMS[code / ITEMS.len().pow(at) % ITEMS.len()];
                        if let Some((_, mode)) = change.filter(|&(pos, _)| pos == at) {
                            html.push_str("<span style=white-space:");
                            html.push_str(mode);
                            html.push('>');
                            html.push_str(if item == ITEMS[4] { " " } else { item });
                            html.push_str("</span>");
                        } else {
                            html.push_str(item);
                        }
                    }
                    html.push_str("</span>");
                    let doc = td_html::document::parse(&html).unwrap();
                    for (css, sheet) in &styles {
                        let styled =
                            StyledDocument::new(&doc, sheet, html.len(), Limits::default())
                                .unwrap();
                        for room in [0., 800.] {
                            dashes += check_short_sequence(&styled, &html, css, room);
                        }
                    }
                }
            }
        }
        assert!(dashes > 0);
    }

    #[test]
    fn line_breaks_size_emergency_and_optional_hyphens() {
        for (text, property, min, whole) in [
            ("a\u{ad}b", "overflow-wrap:anywhere", 16., 16.),
            ("a\u{ad})", "overflow-wrap:anywhere", 8., 16.),
            ("ab\u{ad}cd", "overflow-wrap:break-word", 24., 32.),
            ("ab\u{ad}cd", "word-break:break-all", 16., 32.),
            ("ちょっと", "word-break:keep-all", 32., 32.),
            (
                "ab<span style='letter-spacing:4px'>\u{ad}</span>cd",
                "overflow-wrap:normal",
                28.,
                32.,
            ),
        ] {
            let measured = |room| {
                Laid::new(
                    &format!("<span id=b>{text}</span>"),
                    &format!("#b{{display:inline-block;{property}}}"),
                    room,
                )
                .border("b")
                .width
            };
            let css = format!("body{{{property}}}");
            assert_eq!(measured(0.), min, "{text} {property}");
            assert_eq!(measured(800.), whole, "{text} {property}");
            assert_eq!(widths(text, &css, whole), [whole]);
            assert!(
                widths(text, &css, min).into_iter().all(|w| w <= min),
                "{text} {property}"
            );
        }
    }

    #[test]
    fn line_breaks_wbr_after_spaces_keeps_the_last_opportunity() {
        for css in ["", "body{overflow-wrap:break-word}"] {
            assert_eq!(widths("hello <wbr>world", css, 48.), [40., 40.]);
            assert_eq!(widths("a b <wbr>c", css, 32.), [24., 8.]);
        }
    }

    #[test]
    fn line_breaks_soft_hyphen_moves_with_its_word() {
        for css in ["", "body{overflow-wrap:break-word}"] {
            assert_eq!(widths("a b\u{ad}cde", css, 24.), [8., 16., 24.]);
            assert_eq!(widths("a\u{ad}b\u{ad}cd", css, 20.), [16., 16., 16.]);
            assert_eq!(
                widths(
                    "a b\u{ad}<span style='letter-spacing:-4px'>c</span>def",
                    css,
                    28.
                ),
                [8., 16., 28.]
            );
        }
    }

    #[test]
    fn line_breaks_skip_combining_marks_in_decimal_lookahead() {
        assert_eq!(widths("a .\u{301}1", "", 24.), [8., 24.]);
    }

    #[test]
    fn line_breaks_intrinsic_and_flow_answer_the_same_questions() {
        for text in [
            "ab\u{ad}<img width=8 height=8>",
            "ab\u{ad}<wbr>c",
            "hello <wbr>world",
            "a b <wbr>c",
            "a b\u{ad}cde",
            "ab\u{ad}<i style='display:inline-block;width:8px'></i>c",
            "a <span style=white-space:pre> b</span>",
            "a<img width=8 height=8 style=white-space:nowrap>bc",
            "ab\u{200b}cde",
            "a-<b>bc</b>de",
            "日「本」末",
            "日 本。末",
            "a.co/alpha/beta",
            "a<span style='word-break:break-all'>bcd</span>",
            "e\u{301}fg",
            "1/2",
        ] {
            check_intrinsic_flow(text);
        }
        for prefix in ["a", "( ", "a ", "a\u{ad}", "a x", "a\u{200b}"] {
            for middle in [
                "",
                "<wbr>",
                "<wbr style=white-space:nowrap>",
                " ",
                "<img width=8 height=8>",
            ] {
                for suffix in [
                    "",
                    "b",
                    "!",
                    " c",
                    "<span style=white-space:nowrap>!</span>",
                    "<wbr>",
                ] {
                    check_intrinsic_flow(&format!("{prefix}{middle}{suffix}"));
                }
            }
        }
    }

    fn check_intrinsic_flow(text: &str) {
        let measured = |room| {
            Laid::new(
                &format!("<span id=b>{text}</span>"),
                "#b{display:inline-block}",
                room,
            )
            .border("b")
            .width
        };
        let widest = widths(text, "", 0.).into_iter().fold(0., f64::max);
        let min = measured(0.);
        let max = measured(800.);
        assert_eq!(min, widest, "{text}");
        assert_eq!(widths(text, "", max), [max], "{text}");
    }

    #[test]
    fn line_breaks_zero_width_space() {
        assert_eq!(widths("ab\u{200b}cde", "", 32.), [16., 24.]);
    }
    #[test]
    fn line_breaks_wbr() {
        for html in ["ab<wbr>cde", "ab<span><wbr>c</span>de"] {
            assert_eq!(widths(html, "", 32.), [16., 24.], "{html}");
            assert_eq!(widths(html, "body{white-space:nowrap}", 32.), [40.]);
        }
    }

    #[test]
    fn line_breaks_hyphen() {
        assert_eq!(widths("ab-cde", "", 32.), [24., 24.]);
    }
    #[test]
    fn line_breaks_soft_hyphen() {
        assert_eq!(widths("ab\u{ad}cde", "", 32.), [24., 24.]);
        assert_eq!(widths("ab\u{ad}cde", "", 40.), [40.]);
        assert_eq!(
            widths("ab\u{ad}cde", "body{white-space:nowrap}", 24.),
            [40.]
        );
    }

    #[test]
    fn line_breaks_address() {
        assert_eq!(widths("a.co/alpha/beta", "", 56.), [40., 48., 32.]);
    }
    #[test]
    fn line_breaks_japanese_punctuation() {
        assert_eq!(widths("日<span>本</span>語。末", "", 24.), [16., 24.]);
        assert_eq!(widths("日「本」末", "", 24.), [8., 24., 8.]);
        assert_eq!(widths("日「 本」末", "", 32.), [8., 32., 8.]);
        assert_eq!(widths("日 本。末", "", 24.), [8., 24.]);
    }

    #[test]
    fn line_breaks_keep_nonbreaking_pairs_and_clusters() {
        for html in [
            "ab\u{a0}cd",
            "ab\u{2060}cde",
            "12,345.67",
            "ab<span>cd</span>e",
        ] {
            assert_eq!(
                widths(html, "body{overflow-wrap:normal}", 24.).len(),
                1,
                "{html}"
            );
        }
        assert_eq!(
            widths("a\u{301}bc", "body{word-break:break-all}", 8.),
            [16., 8., 8.]
        );
        assert_eq!(
            widths("🇯🇵🇹🇼", "body{overflow-wrap:anywhere}", 8.),
            [16., 16.]
        );
    }

    #[test]
    fn line_breaks_wrap_policy_and_intrinsic_width() {
        assert_eq!(
            widths("a bcde", "body{word-break:break-all}", 32.),
            [32., 16.]
        );
        assert_eq!(
            widths("a bcde", "body{overflow-wrap:anywhere}", 32.),
            [8., 32.]
        );
        assert_eq!(
            widths("abcdef", "body{overflow-wrap:break-word}", 24.),
            [24., 24.]
        );
        assert_eq!(widths("日本語文", "body{word-break:keep-all}", 16.), [32.]);
        for (mode, want) in [("anywhere", 16.), ("break-word", 48.), ("normal", 48.)] {
            let p = Laid::new(
                "<span id=b>abcdef</span>",
                &format!("#b{{display:inline-block;overflow-wrap:{mode}}}"),
                16.,
            );
            assert_eq!(p.border("b").width, want, "{mode}");
        }
    }

    const IB: &str = "#b{display:inline-block}";

    #[test]
    fn inline_edges_trailing_space_keeps_the_whole_word() {
        for width in [40., 34.] {
            let p = Laid::new("a <span>bc </span>def", "span{padding-right:4px}", width);
            let text: Vec<_> = p.lines().into_iter().map(|(_, _, s)| s).collect();
            if width == 40. {
                assert_eq!(text, ["a bc", "def"]);
            } else {
                assert_eq!(text, ["a", "bc", "def"]);
            }
        }
    }

    fn compare_inline_edges(text: &str, css: &str, expected: f64) {
        assert_eq!(checked_inline_width(text, css), expected, "{text} {css}");
    }

    fn checked_inline_width(text: &str, css: &str) -> f64 {
        let wide = Laid::new(text, css, 800.);
        let widths = |p: &Laid| p.out.lines.iter().map(|l| l.width).collect::<Vec<_>>();
        let lines = widths(&wide);
        let expected = lines.iter().copied().fold(0., f64::max);
        let html = format!("<div id=b>{text}</div>");
        let style = format!("#b{{display:inline-block}}{css}");
        let sized = Laid::new(&html, &style, 800.);
        assert_eq!(sized.border("b").width, expected, "{text} {css}");
        let fitted = Laid::new(text, css, expected);
        assert_eq!(widths(&fitted), lines, "{text} {css}");
        let narrow = Laid::new(&html, &style, 0.);
        // Wrapping at every opportunity independently gives the
        // tight lower bound, including when the measured box is too wide.
        let tight = Laid::new(text, css, 0.);
        let least = tight.out.lines.iter().map(|l| l.width).fold(0., f64::max);
        assert_eq!(narrow.border("b").width, least, "{text} {css}");
        for (room, p) in [(0., &narrow), (800., &sized)] {
            let width = p.border("b").width;
            for l in &p.out.lines {
                assert!(
                    l.width <= width,
                    "{text} {css} {room} {} > {width}",
                    l.width
                );
            }
        }
        expected
    }

    fn check_inline_min(text: &str, mode: &str, expected: f64) {
        let css = format!("span{{white-space:{mode};background:yellow}}");
        let html = format!("<div id=b>{text}</div>");
        let style = format!("#b{{display:inline-block}}{css}");
        let narrow = Laid::new(&html, &style, 0.);
        let width = narrow.border("b").width;
        let fitted = Laid::new(text, &css, expected);
        assert!(fitted.out.lines.iter().all(|l| l.width <= expected));
        assert_eq!(width, expected, "{text} {mode}");
    }

    #[test]
    fn inline_badge_only_its_own_space_hangs() {
        for (mode, prefix, expected) in [
            ("pre-wrap", "a  ", 44.),
            ("pre", "a\t", 84.),
            ("normal", "a \u{200d}", 36.),
        ] {
            let css =
                format!("body{{white-space:{mode}}}span{{white-space:normal;padding-left:20px}}");
            compare_inline_edges(&format!("{prefix}<span> </span>"), &css, expected);
        }
    }

    #[test]
    fn inline_badge_space_hangs_through_controls() {
        for control in [
            "\u{200d}",
            "\u{200b}",
            "\u{2060}",
            "\u{feff}",
            "\u{ad}",
            "\u{200b}\u{200d}",
        ] {
            for (mode, prefix, before) in [
                ("normal", "a", 8.),
                ("normal", "a \u{200d}", 16.),
                ("pre-wrap", "a  ", 24.),
                ("pre", "a\t", 64.),
            ] {
                let css = format!(
                    "body{{white-space:{mode}}}span{{white-space:normal;padding:0 10px}}i{{padding:0 5px}}"
                );
                for (suffix, width) in [
                    (control.to_string(), 20.),
                    (format!("<i>{control}</i>"), 30.),
                    (format!("{control}<br>"), 20.),
                    (format!("<i>{control}</i>b"), 46.),
                ] {
                    let text = format!("{prefix}<span> </span>{suffix}");
                    compare_inline_edges(&text, &css, before + width);
                }
            }
        }
    }

    #[test]
    fn inline_badge_control_sides_fit_without_the_space() {
        let html = "a<span> </span><i>\u{200d}</i>";
        for sides in ["padding-left:10px", "padding-right:10px", "padding:0 5px"] {
            let css = format!("span{{padding:0 10px}}i{{{sides}}}");
            assert_eq!(widths(html, &css, 38.), [38.], "{css}");
            // Closing the badge moves it with the word to a new line.
            let moved = Laid::new(&format!("aa {html}"), &css, 38.);
            assert_eq!(moved.out.lines.len(), 2, "{css}");
            let line = &moved.out.lines[1];
            assert_eq!(line.width, 38., "{css}");
            assert_eq!(line.inlines()[0].border.width, 20.);
            assert_eq!(line.inlines()[1].border.x, 28.);
        }
    }

    #[test]
    fn inline_badge_deferred_dash_includes_both_sides() {
        // The next 4 px letter fits beside the taller float, the 28 px
        // hyphenated prefix only below both.
        let css = "div{float:left;width:6px;height:30px}#short{float:right;height:10px}
                   span{padding:0 6px}i{letter-spacing:-4px}";
        let html = "<div id=short></div><div></div>a<span>\u{ad}</span><i>b</i>ccc";
        let p = Laid::new(html, css, 32.);
        let line = &p.out.lines[0];
        assert_eq!((line.y, line.width), (30., 28.));
        assert_eq!(line.end(), LineEnd::Wrap);
    }

    #[test]
    fn inline_controls_fit_the_opening_side() {
        for (html, css) in [
            ("aaaa <span>&#xad;</span>", "span{padding-left:20px}"),
            (
                "aaaa<wbr><span>&#x200b;</span>",
                "span{padding-left:20px;padding-right:5px;margin-right:-5px}",
            ),
        ] {
            assert_eq!(widths(html, css, 32.), [32., 20.], "{html}");
            assert_eq!(checked_inline_width(html, css), 52.);
        }
    }

    #[test]
    fn inline_controls_descend_past_floats() {
        for side in ["left", "right"] {
            for edge in ["padding-left:30px", "padding-right:30px", "padding:0 15px"] {
                let html = "<div></div><span>&#x200b;</span>";
                let css = format!("div{{float:{side};width:16px;height:30px}}span{{{edge}}}");
                for (room, y) in [(40., 30.), (46., 0.)] {
                    let p = Laid::new(html, &css, room);
                    let line = &p.out.lines[0];
                    assert_eq!(line.y, y, "{css} {room}");
                    assert_eq!(line.width, 30.);
                    assert_eq!(line.inlines()[0].border.width, 30.);
                }
            }
        }
    }

    #[test]
    fn inline_controls_consume_the_initial_indent() {
        let css = "#b{text-indent:15px}span{padding:0 10px}";
        for (tail, expected) in [("", 35.), ("<br>a", 35.), ("a", 43.)] {
            let html = format!("<div id=b><span>&#x200b;</span>{tail}</div>");
            let style = format!("#b{{display:inline-block}}{css}");
            for room in [0., 800.] {
                let p = Laid::new(&html, &style, room);
                assert_eq!(p.border("b").width, expected, "{html} {room}");
                let direct = Laid::new(&html, css, room);
                assert_eq!(direct.out.lines[0].width, expected, "{html} {room}");
                if tail.starts_with("<br>") {
                    assert_eq!(direct.out.lines[1].width, 8.);
                }
            }
        }
    }

    fn check_control(c: char, html: &str, css: &str) {
        let doc = td_html::document::parse(html).unwrap();
        let direct =
            StyledDocument::new(&doc, &sheets(css), html.len(), Limits::default()).unwrap();
        let style = format!("#b{{display:inline-block}}{css}");
        for room in [0., 800.] {
            let width = Laid::new(html, &style, room).border("b").width;
            let laid = layout(&direct, &mut Metrics, &Request::new(room, 600.)).unwrap();
            let widest = laid.lines.iter().map(|l| l.width).fold(0., f64::max);
            assert_eq!(width, widest, "{html:?} {css} room {room}");
            let fit = layout(&direct, &mut Metrics, &Request::new(width, 600.)).unwrap();
            if room > 0. {
                assert_eq!(fit.lines.len(), laid.lines.len(), "{html:?} {css} {width}");
            }
            let mut seen = false;
            for line in &fit.lines {
                assert!(
                    line.width <= width,
                    "{html:?} {css} {room} {} > {width}",
                    line.width
                );
                for f in &line.fragments {
                    crate::inline::replay(&direct, &mut Metrics, f, f.style, |e| {
                        seen |= e.shown == c || (c == '\u{ad}' && e.shown == '-');
                    })
                    .unwrap();
                }
            }
            assert!(seen, "{html:?} {css} {room}");
        }
    }

    #[test]
    fn inline_controls_measure_wrap_and_replay() {
        for c in ['\u{ad}', '\u{200b}', '\u{200d}', '\u{2060}', '\u{feff}'] {
            for sides in [
                "padding-left:20px",
                "padding-right:20px",
                "padding:0 10px",
                "background:red",
            ] {
                for indent in [0, 15, -4] {
                    for mode in ["pre-wrap", "normal", "pre", "nowrap", "break-spaces"] {
                        let css = format!(
                            "#b{{text-indent:{indent}px}}span{{white-space:{mode};{sides}}}"
                        );
                        for (before, after) in [
                            ("", ""),
                            ("", "a"),
                            ("aaaa ", ""),
                            ("aaaa<wbr>", ""),
                            ("aaaa ", "a"),
                            ("a ", "\t"),
                            ("", "\t\tb"),
                            ("a", "\u{200b}"),
                            ("", "<br>b"),
                            ("a ", " b"),
                            ("a ", "\u{2060}a"),
                            ("a ", "\t\t"),
                            ("a ", "<wbr>"),
                            ("a ", "<br>"),
                        ] {
                            let html = format!("<div id=b>{before}<span>{c}{after}</span></div>");
                            check_control(c, &html, &css);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn inline_edges_replay_a_dash_with_both_sides() {
        let css = "span{padding:0 5px}";
        for (html, room, expected) in [
            ("<span>ab\u{ad}</span>cd", 34., "ab-"),
            ("ab<span>\u{ad}</span>cd", 34., "ab-"),
            ("<span>a \u{200b}</span>b", 18., "a\u{200b}"),
        ] {
            let doc = td_html::document::parse(html).unwrap();
            let styled =
                StyledDocument::new(&doc, &sheets(css), html.len(), Limits::default()).unwrap();
            let out = layout(&styled, &mut Metrics, &Request::new(room, 600.)).unwrap();
            let line = &out.lines[0];
            assert_eq!(line.width, room, "{html:?}");
            assert_eq!(line.end(), LineEnd::Wrap);
            let mut shown = String::new();
            for f in &line.fragments {
                crate::inline::replay(&styled, &mut Metrics, f, f.style, |e| {
                    if e.advance > 0 || e.shown == '\u{200b}' {
                        shown.push(e.shown);
                    }
                })
                .unwrap();
            }
            assert_eq!(shown, expected, "{html:?}");
            checked_inline_width(html, css);
        }
    }

    #[test]
    fn inline_edges_min_after_hanging_gap() {
        check_inline_min("aaaa <span>   </span>", "pre-wrap", 32.);
        check_inline_min("a <span> </span>", "pre", 8.);
    }

    #[test]
    fn inline_edges_min_after_image() {
        check_inline_min("<img width=40 height=10><span>   </span>", "pre-wrap", 40.);
    }

    #[test]
    fn inline_edges_min_repeated_kept_tabs() {
        check_inline_min("<span>a\t\t</span>", "pre-wrap", 64.);
        check_inline_min("<span>a\t\t</span>", "pre", 128.);
    }

    #[test]
    fn inline_edges_kept_space_before_moved_right_side_wraps() {
        let p = Laid::new(
            "a <span>b  </span>",
            "span{white-space:pre-wrap;padding-right:10px}",
            32.,
        );
        let ends = p.out.lines.iter().map(|l| l.end()).collect::<Vec<_>>();
        assert_eq!(ends, [LineEnd::Wrap, LineEnd::Wrap, LineEnd::End]);
    }

    #[test]
    fn inline_edges_keep_spaces_fitting_their_own_line() {
        for mode in ["pre", "pre-wrap", "break-spaces"] {
            let css = format!("span{{white-space:{mode};background:yellow}}");
            compare_inline_edges("xxxx a<span>     </span>", &css, 88.);
            let p = Laid::new("xxxx a<span>     </span>", &css, 48.);
            assert!(p.out.lines.iter().all(|l| l.width <= 48.));
            assert_eq!(
                p.lines().iter().map(|l| l.2.as_str()).collect::<String>(),
                "xxxxa     "
            );
        }
    }

    #[test]
    fn inline_edges_compare_kept_spaces_before_the_next_word() {
        compare_inline_edges(
            "xxxx a<span>     b</span>",
            "span{white-space:pre-wrap;padding:0 5px}",
            106.,
        );
    }

    #[test]
    fn inline_edges_wrap_a_kept_tab_using_the_actual_pen() {
        let css = "span{white-space:pre-wrap;background:yellow}";
        compare_inline_edges("<span>abcdef c\td</span>", css, 136.);
        let p = Laid::new("<span>abcdef c\td</span>", css, 64.);
        assert!(p.out.lines.iter().all(|l| l.width <= 64.));
        assert_eq!(
            p.lines().iter().map(|l| l.2.as_str()).collect::<String>(),
            "abcdef c\td"
        );
        let exact = Laid::new("<span>abc\t</span>", css, 64.);
        assert_eq!(exact.out.lines.len(), 1);
    }

    #[test]
    fn inline_edges_kept_spaces_descend_beside_a_float() {
        let p = Laid::new(
            "<div></div><span>a   </span>",
            "div{float:left;width:24px;height:30px}span{white-space:pre;background:red}",
            40.,
        );
        assert_eq!(p.lines(), [(30., 0., "a   ".into())]);
    }

    #[test]
    fn inline_edges_count_kept_spaces_past_the_limit() {
        let limits = Limits {
            line_scalars: 2,
            ..Limits::default()
        };
        let pre = Laid::with(
            "<span>a  </span>",
            "span{white-space:pre;background:red}",
            80.,
            limits,
        );
        assert_eq!(pre.out.cuts.lines, 1);
        let wrap = Laid::with(
            "<span>a  </span>",
            "span{white-space:pre-wrap;background:red}",
            80.,
            limits,
        );
        assert_eq!(wrap.out.cuts.lines, 0);
        assert_eq!(wrap.lines(), [(0., 0., "a ".into()), (20., 0., " ".into())]);
    }

    #[test]
    fn inline_edges_blank_has_the_same_minimum_as_empty() {
        for (lead, width) in [("a", 38.), ("aaaa", 62.), ("<img width=8 height=8>", 30.)] {
            for content in ["", " "] {
                let html = format!("<div id=b>{lead}<span>{content}</span></div>");
                let p = Laid::new(&html, "#b{display:inline-block}span{padding:0 15px}", 0.);
                assert_eq!(p.border("b").width, width, "{html}");
                assert!(p.out.lines.iter().all(|l| l.width <= width));
            }
        }
    }

    /// Compare the natural (unconstrained) line with the measured
    /// maximum, then fit the same content at its minimum.
    #[test]
    fn inline_edges_short_sequences_measure_like_the_lines() {
        let neighbors = ["", "a", "a ", " a", "a a", "<img width=8 height=8>"];
        for mode in ["normal", "pre", "pre-wrap", "break-spaces", "nowrap"] {
            let css = format!("span{{white-space:{mode};padding:0 5px}}");
            for left in neighbors {
                for inside in [
                    "",
                    "a",
                    " ",
                    "  ",
                    " a",
                    "a ",
                    "a b",
                    "\t",
                    "a\t",
                    "a\t\t",
                    "a  ",
                    "a \tb",
                    "<img width=8 height=8>",
                    "<img width=8 height=8> ",
                ] {
                    for right in neighbors {
                        let text = format!("{left}<span>{inside}</span>{right}");
                        checked_inline_width(&text, &css);
                    }
                }
            }
        }
    }

    #[test]
    fn inline_edges_compare_kept_spaces() {
        for (text, style, width) in [
            ("<span>a   </span>", "pre-wrap;padding:0 5px", 42.),
            ("<span>a   </span>", "pre;background:yellow", 32.),
            ("<span>a </span>", "nowrap;background:yellow", 16.),
            ("<span>a  </span>", "break-spaces;vertical-align:super", 24.),
            ("<span>  </span>", "pre-wrap;padding:0 5px", 26.),
            ("<span>a\t</span>", "pre-wrap;padding:0 5px", 69.),
            ("<span>a<i>  </i></span>", "pre-wrap;padding:0 5px", 34.),
            (
                "<span><img width=20 height=10> </span>",
                "nowrap;padding:0 5px",
                38.,
            ),
        ] {
            compare_inline_edges(text, &format!("span{{white-space:{style}}}"), width);
        }
    }

    #[test]
    fn inline_edges_compare_kept_space_after_a_collapsed_gap() {
        compare_inline_edges(
            "a <span> </span>",
            "span{white-space:pre;background:red}",
            24.,
        );
    }

    #[test]
    fn inline_edges_compare_tab_when_its_word_moves() {
        compare_inline_edges(
            "<span>ab c\t</span>",
            "span{white-space:pre-wrap;padding:0 5px}",
            69.,
        );
    }

    #[test]
    fn inline_edges_compare_breaks_inside_a_badge() {
        for (text, css, width) in [
            ("<span><br>a</span>", "span{padding-left:10px}", 18.),
            ("<span><br><br>a</span>", "span{padding:0 10px}", 28.),
            ("<span>a<br></span>", "span{padding-right:10px}", 10.),
            ("<span><br></span>", "span{padding:0 10px}", 20.),
            ("a<span></span>b", "span{padding:0 5px}", 26.),
            (
                "<span><img width=8 height=8></span>",
                "span{padding:0 5px}",
                18.,
            ),
        ] {
            compare_inline_edges(text, css, width);
        }
    }

    #[test]
    fn inline_edges_compare_interrupted_sides() {
        for (text, width) in [
            ("<span><div>a</div></span>", 8.),
            ("<span>a<div>a</div></span>", 28.),
            ("<span><div>a</div>b</span>", 28.),
            ("<span><i><div>a</div></i></span>", 8.),
        ] {
            compare_inline_edges(text, "span{padding:0 20px}i{padding:0 7px}", width);
        }
    }

    #[test]
    fn inline_edges_trim_only_hanging_spaces_in_an_empty_badge() {
        let css = "span{padding:0 10px;border:1px solid}";
        for tail in ["", "<br>"] {
            let text = format!("a<span> </span>{tail}");
            let laid = Laid::new(&text, css, 100.);
            let line = &laid.out.lines[0];
            assert_eq!(line.inlines()[0].border.width, 22.);
            assert_eq!(laid.lines()[0].2, "a");
            compare_inline_edges(&text, css, 30.);
        }
        compare_inline_edges("a<span> </span>b", css, 46.);
        compare_inline_edges("a<span> </span> b", css, 46.);
        compare_inline_edges("a<span><span> </span></span>", css, 52.);
        compare_inline_edges("a <span></span>", css, 38.);
        let wrapped = Laid::new("a<span> </span>b", css, 30.);
        assert_eq!(
            wrapped.lines(),
            [(0., 0., "a".into()), (20., 0., "b".into())]
        );
        assert_eq!(wrapped.out.lines[0].inlines()[0].border.width, 22.);
    }

    #[test]
    fn inline_edges_nowrap_images_before_a_soft_space() {
        let p = Laid::new(
            "<span><img width=10 height=10><img width=10 height=10><b> </b></span>",
            "span{white-space:nowrap;padding-right:10px}b{white-space:normal}",
            24.,
        );
        assert_eq!(p.out.lines.len(), 1);
        assert_eq!(p.out.lines[0].width, 30.);
    }

    #[test]
    fn inline_edges_no_second_left_edge_after_break() {
        let p = Laid::new("<span>a<br></span> b", "span{padding-left:10px}", 100.);
        assert!(p.out.lines[1].inlines().is_empty());
        assert_eq!(p.lines()[1].2, "b");
    }

    #[test]
    fn inline_edges_preserved_spaces_and_nowrap_keep_their_sides() {
        for ws in ["pre", "pre-wrap"] {
            let p = Laid::new(
                "<span>   </span>b",
                &format!("span{{white-space:{ws};padding:0 5px;border:1px solid}}"),
                100.,
            );
            let l = &p.out.lines[0];
            assert_eq!(l.inlines().len(), 1);
            assert_eq!(l.inlines()[0].border.width, l.width - 8.);
            assert_eq!(l.fragments.last().unwrap().x, l.width - 8.);
        }
        let p = Laid::new(
            "a<span><i> </i>b</span>",
            "span{padding-left:10px}i{white-space:nowrap;padding-left:4px}",
            100.,
        );
        let l = &p.out.lines[0];
        let gap = l.fragments.iter().find(|f| f.x == 22.).unwrap().width;
        assert_eq!(l.fragments.last().unwrap().x, 22. + gap);
    }

    #[test]
    fn inline_edges_top_and_bottom_align_a_whole_subtree() {
        let p = Laid::new(
            "<span><img width=10 height=30>x</span><i>y<b>z</b></i>",
            "span{vertical-align:top}i{vertical-align:bottom}b{vertical-align:-16px}",
            100.,
        );
        let l = &p.out.lines[0];
        assert_eq!(l.height, 36.);
        assert_eq!(l.replaced[0].y, 0.);
        assert_eq!(l.text_baseline(0), 30.);
        assert_eq!(l.text_baseline(1), 15.);
        assert_eq!(l.text_baseline(2), 31.);
        let p = Laid::new(
            "<span><i>x</i><b>y</b></span>",
            "span{vertical-align:top}i{vertical-align:10px}b{vertical-align:bottom}",
            100.,
        );
        let l = &p.out.lines[0];
        assert_eq!(l.height, 30.);
        assert_eq!(l.text_baseline(0), 15.);
        assert_eq!(l.text_baseline(1), 25.);
        assert_eq!(l.inlines()[0].border.y, 10.);
    }

    #[test]
    fn inline_edges_empty_decoration_can_have_zero_net_advance() {
        let p = Laid::new(
            "a<span></span>b",
            "span{margin-left:-8px;padding-left:8px;background:red}",
            100.,
        );
        assert_eq!(p.out.lines[0].width, 16.);
        assert_eq!(p.out.lines[0].inlines()[0].border.width, 8.);
    }

    #[test]
    fn inline_edges_stay_with_an_image() {
        let p = Laid::new(
            "<div id=b><span><img width=20 height=10></span></div>",
            "#b{display:inline-block}span{padding:0 10px}",
            30.,
        );
        assert_eq!(p.border("b").width, 40.);
    }
    #[test]
    fn inline_edges_move_below_a_float() {
        let p = Laid::new(
            "<div></div><span>abc</span>",
            "div{float:left;width:16px;height:30px}span{padding-right:4px}",
            40.,
        );
        assert_eq!(p.lines(), [(30., 0., "abc".into())]);
    }

    #[test]
    fn inline_edges_keep_the_initial_indent_and_trim_later_spaces() {
        for content in ["<img width=20 height=10>", "<i id=b></i>"] {
            let css = "div{white-space:pre-wrap}span{border:1px solid;padding:4px}i{display:inline-block;width:20px;height:10px}";
            for (first, width) in [("", 46.), ("a", 30.)] {
                let html = format!("<div>{first}  <span>{content}</span></div>");
                let p = Laid::new(&html, css, 20.);
                let l = p.out.lines.last().unwrap();
                assert_eq!(l.width, width);
                assert_eq!(l.inlines()[0].border.width, 30.);
            }
        }
    }

    #[test]
    fn inline_edges_preserve_opportunities_around_images() {
        let p = Laid::new(
            "a <span><img width=10 height=10></span>def",
            "span{padding-right:6px}",
            28.,
        );
        assert_eq!(p.out.lines[1].width, 16.);
        assert_eq!(p.lines()[2].2, "def");
        let p = Laid::new(
            "<div></div><span><img width=10 height=10><img width=10 height=10></span>",
            "div{float:left;width:16px;height:60px}span{padding-right:6px}",
            40.,
        );
        assert_eq!(p.out.lines[0].y, 0.);
        assert_eq!(p.out.lines[0].width, 10.);
    }

    #[test]
    fn inline_edges_closing_side_respects_nowrap_content() {
        let p = Laid::new(
            "a <span><i>bc</i></span>",
            "span{padding-right:10px}i{white-space:nowrap}",
            20.,
        );
        assert_eq!(p.lines()[1].2, "bc");
        assert_eq!(p.out.lines[1].width, 26.);
    }

    #[test]
    fn inline_edges_window_refunds_each_slice() {
        let html =
            "<table><tr><td><span>a</span><tr><td><span>b</span><tr><td><span>c</span></table>";
        let doc = td_html::document::parse(html).unwrap();
        let sheets = sheets("span{padding:2px}table{border-spacing:0}");
        let styled = StyledDocument::new(
            &doc,
            &sheets,
            html.len(),
            Limits {
                fragments: 2,
                ..Limits::default()
            },
        )
        .unwrap();
        let mut request = Request::new(120., 100.);
        request.window = Some(45.0..55.0);
        let partial = layout(&styled, &mut Metrics, &request).unwrap();
        assert_eq!(partial.lines.len(), 1);
        assert_eq!(partial.lines[0].inlines().len(), 1);
    }

    #[test]
    fn inline_edges_intrinsic_trailing_space() {
        for (width, following) in [(100., ""), (20., ""), (20., "cd")] {
            let p = Laid::new(
                &format!("<div id=b><span>ab </span>{following}</div>"),
                "#b{display:inline-block}span{padding-right:10px}",
                width,
            );
            assert_eq!(p.border("b").width, 26.);
        }
    }

    #[test]
    fn inline_edges_end_after_a_hard_break() {
        let p = Laid::new(
            "<span>aa<br></span>",
            "span{border:2px solid;padding:0 6px}",
            80.,
        );
        let line = &p.out.lines[1];
        assert_eq!(line.width, 8.);
        let b = line.inlines()[0];
        assert!(!b.first && b.last);
    }

    #[test]
    fn inline_edges_include_unbroken_spaces_inside_the_border() {
        let p = Laid::new(
            "a<span> x </span>b",
            "span{background:red;border:1px solid}",
            80.,
        );
        let b = p.out.lines[0].inlines()[0].border;
        assert_eq!((b.x, b.width), (8., 26.));
    }

    #[test]
    fn inline_edges_ignore_empty_raised_child() {
        let p = Laid::new(
            "<span><i></i>x</span>",
            "span{vertical-align:top}i{vertical-align:20px}",
            80.,
        );
        assert_eq!(p.out.lines[0].height, 20.);
    }

    #[test]
    fn inline_edges_replay_unbroken_spaces_and_nested_sides() {
        for html in [
            "a<span> hi </span>b",
            "a<span> <i>x</i> </span>b",
            "a<span><i> x </i></span>b",
            "a<span> hi</span>b",
            "a<span>hi </span>b",
        ] {
            let doc = td_html::document::parse(html).unwrap();
            let sheets =
                sheets("span{margin:0 20px;padding:0 8px;border:2px solid}i{padding:0 2px}");
            let styled = StyledDocument::new(&doc, &sheets, html.len(), Limits::default()).unwrap();
            let out = layout(&styled, &mut Metrics, &Request::new(200., 100.)).unwrap();
            let l = &out.lines[0];
            for f in &l.fragments {
                crate::inline::replay(&styled, &mut Metrics, f, f.style, |_| {}).unwrap();
            }
            let outer = l.inlines()[0].border;
            assert_eq!(outer.x, 28.);
            for f in l.fragments.iter().skip(1).take(l.fragments.len() - 2) {
                assert!(
                    f.x >= outer.x + 10. && f.x + f.width <= outer.x + outer.width - 10.,
                    "{html}: {l:?}"
                );
            }
        }
    }

    #[test]
    fn inline_edges_measure_empty_elements_as_items() {
        for (html, css, room, want) in [
            ("a <span></span>", "padding:0 10px", 80., 36.),
            ("a <span></span>dddd", "padding:0 10px", 20., 52.),
            ("<span></span> a", "padding-left:10px", 8., 10.),
        ] {
            let p = Laid::new(
                &format!("<div id=b>{html}</div>"),
                &format!("#b{{display:inline-block}}span{{{css}}}"),
                room,
            );
            assert_eq!(p.border("b").width, want);
        }
    }

    #[test]
    fn inline_edges_clamp_negative_padding() {
        let p = Laid::new(
            "<span>x</span>",
            "span{padding:min(-10px, 5%);border:1px solid}",
            60.,
        );
        assert_eq!(p.out.lines[0].width, 10.);
        assert_eq!(p.out.lines[0].inlines()[0].border.height, 22.);
    }

    #[test]
    fn inline_edges_atomic_keeps_parent_wrap_policy() {
        let p = Laid::new(
            "<span><i>a<img width=20 height=10></i></span>",
            "span{padding-right:10px}i{white-space:nowrap}",
            30.,
        );
        assert_eq!(p.out.lines[0].width, 38.);
    }

    #[test]
    fn inline_edges_keep_neighboring_cells_in_a_single_row() {
        let p = Laid::new(
            "<span><i id=a>x</i><i id=b>y</i></span>",
            "span{background:blue}i{display:table-cell}",
            100.,
        );
        assert_eq!(p.border("a").y, p.border("b").y);
        assert!(p.border("b").x > p.border("a").x);
    }

    #[test]
    fn inline_edges_charge_fragments_and_keep_slices_in_a_window() {
        let html = "<span>aa<br>bb<br>cc</span>";
        let doc = td_html::document::parse(html).unwrap();
        let sheets = sheets("span{padding:4px;border:1px solid}");
        let styled = StyledDocument::new(&doc, &sheets, html.len(), Limits::default()).unwrap();
        let mut request = Request::new(120., 100.);
        let full = layout(&styled, &mut Metrics, &request).unwrap();
        request.window = Some(21.0..39.0);
        let partial = layout(&styled, &mut Metrics, &request).unwrap();
        assert_eq!(partial.lines.as_slice(), &full.lines[1..2]);
        assert!(partial.output_bytes < full.output_bytes);
        request.window = None;
        request.bytes = Some(full.page_bytes - 1);
        assert!(matches!(
            layout(&styled, &mut Metrics, &request),
            Err(Error::Limit("MAX_PAGE_BYTES"))
        ));
        let limited = StyledDocument::new(
            &doc,
            &sheets,
            html.len(),
            Limits {
                fragments: 5,
                ..Limits::default()
            },
        )
        .unwrap();
        assert!(matches!(
            layout(&limited, &mut Metrics, &Request::new(120., 100.)),
            Err(Error::Limit("MAX_FRAGMENTS"))
        ));
    }

    #[test]
    fn inline_edges_keep_leading_padding_after_a_trimmed_space() {
        let p = Laid::new("ab<span> cd</span>", "span{padding:0 4px}", 24.);
        assert_eq!(p.lines(), [(0., 0., "ab".into()), (20., 4., "cd".into())]);
        let piece = p.out.lines[1].inlines()[0];
        assert!(piece.first && piece.last);
        assert_eq!(piece.border.width, 24.);
        let p = Laid::new(
            "<span><i></i>x</span>",
            "span{padding-left:8px}i{vertical-align:super}",
            50.,
        );
        assert_eq!(p.out.lines[0].fragments[0].x, 8.);
    }

    #[test]
    fn inline_edges_measure_only_the_first_and_last_slices() {
        let p = Laid::new(
            "a <span>bc de fg</span>",
            "span{margin:0 2px;border:1px solid;padding:4px 3px}",
            32.,
        );
        let pieces = p
            .out
            .lines
            .iter()
            .flat_map(|l| l.inlines())
            .map(|s| (s.first, s.last, rect(s.border)))
            .collect::<Vec<_>>();
        assert_eq!(
            pieces,
            [
                (true, false, (2., -5., 20., 30.)),
                (false, false, (0., -5., 16., 30.)),
                (false, true, (0., -5., 20., 30.))
            ]
        );
        let p = Laid::new(
            "<span></span>a",
            "span{padding:3px 5px;border:1px solid;margin-left:4px}",
            30.,
        );
        assert_eq!(p.out.lines[0].fragments[0].x, 16.);
        assert_eq!(
            rect(p.out.lines[0].inlines()[0].border),
            (4., -4., 12., 28.)
        );
    }

    #[test]
    fn inline_edges_align_keywords_and_nested_text() {
        for (align, rise) in [
            ("super", 6.40625),
            ("sub", -3.203125),
            ("middle", -1.),
            ("text-top", 0.),
            ("text-bottom", 0.),
            ("bottom", 0.),
            ("top", 0.),
        ] {
            let p = Laid::new(
                "a<span>b</span>c",
                &format!("span{{vertical-align:{align}}}"),
                80.,
            );
            let l = &p.out.lines[0];
            assert_eq!(l.baseline - l.text_baseline(1), rise, "{align}");
            assert_eq!(l.text_baseline(0), l.text_baseline(2));
        }
    }

    #[test]
    fn inline_edges_move_a_word_and_slice_the_badge_once_per_side() {
        let css = "span{padding:4px 3px;border:1px solid;margin:11px 2px}";
        let p = Laid::new("a <span>bc de</span>f", css, 32.);
        assert_eq!(
            p.lines(),
            [
                (0., 0., "a".into()),
                (20., 6., "bc".into()),
                (40., 0., "def".into())
            ]
        );
        assert_eq!(
            p.out.lines.iter().map(|l| l.width).collect::<Vec<_>>(),
            [8., 22., 30.]
        );
        assert_eq!(p.out.lines[2].fragments.last().unwrap().x, 22.);
        let p = Laid::new("a <span>bc</span>", css, 40.);
        assert_eq!(p.lines(), [(0., 0., "a".into()), (20., 6., "bc".into())]);
        assert_eq!(p.out.lines[1].width, 28.);
    }

    #[test]
    fn inline_edges_in_nested_generated_and_intrinsic_content() {
        let css="span{padding:0 10%;margin-left:-2px}i{border:2px solid}span::before{content:'x';padding-left:4px}";
        let p = Laid::new("<span><i>y</i>z</span>", css, 100.);
        assert_eq!(p.out.lines[0].width, 50.);
        assert_eq!(
            p.out.lines[0]
                .fragments
                .iter()
                .map(|f| f.x)
                .collect::<Vec<_>>(),
            [12., 22., 32.]
        );
        let p = Laid::new(
            "<div id=b><span>xyz</span></div>",
            "#b{display:inline-block}span{padding:0 4px;margin-right:2px}",
            120.,
        );
        assert_eq!(p.border("b").width, 34.);
    }

    #[test]
    fn inline_edges_shift_text_and_atomic_baselines() {
        let p = Laid::new(
            "a<span>b<i>c</i></span>d",
            "span{vertical-align:6px}i{vertical-align:-50%;line-height:20px}",
            100.,
        );
        let l = &p.out.lines[0];
        assert_eq!((l.baseline, l.height), (21., 30.));
        let p = Laid::new(
            "a<img width=10 height=30>b",
            "img{vertical-align:bottom}",
            100.,
        );
        let l = &p.out.lines[0];
        assert_eq!((l.baseline, l.height, l.replaced[0].y), (25., 30., 0.));
        let p = Laid::new(
            "a<span id=b>b</span>c",
            "#b{display:inline-block;vertical-align:5px}",
            100.,
        );
        assert_eq!((p.out.lines[0].baseline, p.out.lines[0].height), (20., 25.));
        assert_eq!(p.border("b").y, 0.);
    }

    /// Shrink-to-fit, placed where its line puts it, a placeholder its
    /// border box there, and its lines right after the line holding it.
    #[test]
    fn an_inline_block_is_laid_whole_in_its_line() {
        let laid = Laid::new("<p>ab <span id=b>cd ef</span> gh", IB, 200.0);
        assert_eq!(rect(laid.border("b")), (24.0, 0.0, 40.0, 20.0));
        assert_eq!(laid.placeholder("b"), (0, laid.border("b")));
        assert_eq!(
            laid.lines(),
            vec![(0.0, 0.0, "ab [b] gh".into()), (0.0, 24.0, "cd ef".into()),]
        );
        let holding = &laid.out.lines[0];
        assert_eq!(
            (holding.height, holding.baseline, holding.width),
            (20.0, 15.0, 88.0)
        );
        // Its box, then its block's, in postorder.
        assert_eq!(laid.out.boxes.len(), 4);
        // A placeholder fits the padding a replaced fragment had; an
        // item laid apart is the size DESIGN.md's bounds charge.
        assert_eq!(std::mem::size_of::<ReplacedFragment>(), 48);
        assert_eq!(std::mem::size_of::<crate::block::float::Item>(), 136);
    }

    /// Its baseline is its last line's, padding and all; past a set
    /// height, still its last line's; its bottom margin edge with no line
    /// or where its overflow is not visible (CSS 2.2 §10.8.1).
    #[test]
    fn its_baseline_is_its_last_lines_or_its_bottom_margin_edge() {
        // Two lines from 10 px down: the last's baseline is 45 px down.
        let laid = Laid::new(
            "<p>ab <span id=b>cd<br>ef</span> gh",
            "#b{display:inline-block;padding-top:10px}",
            200.0,
        );
        let holding = &laid.out.lines[0];
        assert_eq!(
            (holding.y, holding.height, holding.baseline),
            (0.0, 50.0, 45.0)
        );
        assert_eq!(rect(laid.border("b")), (24.0, 0.0, 16.0, 50.0));
        assert_eq!(laid.lines()[2], (30.0, 24.0, "ef".into()));
        // A set height taller than its line.
        let laid = Laid::new(
            "<p>ab <span id=b>cd</span>",
            "#b{display:inline-block;height:50px}",
            200.0,
        );
        let holding = &laid.out.lines[0];
        assert_eq!((holding.height, holding.baseline), (50.0, 15.0));
        assert_eq!(rect(laid.border("b")), (24.0, 0.0, 16.0, 50.0));
        // A set height shorter than its lines, which overflow it: still
        // the last line's, 35 px down.
        let laid = Laid::new(
            "<p>ab <span id=b>cd<br>ef</span>",
            "#b{display:inline-block;height:10px}",
            200.0,
        );
        let holding = &laid.out.lines[0];
        assert_eq!((holding.height, holding.baseline), (40.0, 35.0));
        assert_eq!(rect(laid.border("b")), (24.0, 0.0, 16.0, 10.0));
        // Overflow hidden: its bottom margin edge.
        let laid = Laid::new(
            "<p>ab <span id=b>cd</span>",
            "#b{display:inline-block;overflow:hidden;margin-bottom:4px}",
            200.0,
        );
        let holding = &laid.out.lines[0];
        assert_eq!((holding.height, holding.baseline), (29.0, 24.0));
        assert_eq!(rect(laid.border("b")), (24.0, 0.0, 16.0, 20.0));
        assert_eq!(laid.lines()[1], (0.0, 24.0, "cd".into()));
        // Overflow clip, as visible: its last line's.
        let laid = Laid::new(
            "<p>ab <span id=b>cd</span>",
            "#b{display:inline-block;overflow:clip;margin-bottom:4px}",
            200.0,
        );
        let holding = &laid.out.lines[0];
        assert_eq!((holding.height, holding.baseline), (24.0, 15.0));
        // Empty: its bottom margin edge, on the line's baseline.
        let laid = Laid::new(
            "<p>ab <span id=b></span>",
            "#b{display:inline-block;width:10px;height:6px}",
            200.0,
        );
        assert_eq!(laid.out.lines.len(), 1);
        assert_eq!(laid.out.lines[0].height, 20.0);
        assert_eq!(rect(laid.border("b")), (24.0, 9.0, 10.0, 6.0));
        assert_eq!(laid.placeholder("b"), (0, laid.border("b")));
        // Its own lines alone count: not a paragraph's before it, nor a
        // float's in it, nor a table's in it.
        let laid = Laid::new(
            "<p>x<p>ab <span id=b></span>",
            "#b{display:inline-block;width:10px;height:6px}",
            200.0,
        );
        assert_eq!(rect(laid.border("b")), (24.0, 29.0, 10.0, 6.0));
        let laid = Laid::new(
            "<p>ab <span id=b><span id=f>F</span></span>",
            "#b{display:inline-block}#f{float:left}",
            200.0,
        );
        let holding = &laid.out.lines[0];
        assert_eq!((holding.height, holding.baseline), (25.0, 20.0));
        let laid = Laid::new(
            "<p>ab <span id=b>cd<table><tr><td>xx</table></span>",
            "#b{display:inline-block}table{border-spacing:0}",
            200.0,
        );
        let holding = &laid.out.lines[0];
        assert_eq!((holding.height, holding.baseline), (40.0, 15.0));
        assert_eq!(rect(laid.border("b")), (24.0, 0.0, 16.0, 40.0));
    }

    /// Its margins take room in the line, negative ones giving it back.
    #[test]
    fn its_margins_take_room_and_give_it_back() {
        let laid = Laid::new(
            "<p>ab <span id=b>cd</span> gh",
            "#b{display:inline-block;margin:3px 4px 5px 6px}",
            200.0,
        );
        // A margin box 26 by 28, its baseline 18 px down.
        let holding = &laid.out.lines[0];
        assert_eq!((holding.height, holding.baseline), (28.0, 18.0));
        assert_eq!(rect(laid.border("b")), (30.0, 3.0, 16.0, 20.0));
        assert_eq!(laid.placeholder("b").1, laid.border("b"));
        assert_eq!(laid.out.lines[0].fragments[1].x, 50.0);
        assert_eq!(laid.lines()[1], (3.0, 30.0, "cd".into()));
        // Negative: a margin box 8 by 15, its baseline 10 px down.
        let laid = Laid::new(
            "<p>ab <span id=b>cd</span> gh",
            "#b{display:inline-block;margin:-5px 0 0 -8px}",
            200.0,
        );
        let holding = &laid.out.lines[0];
        assert_eq!((holding.height, holding.baseline), (20.0, 15.0));
        assert_eq!(rect(laid.border("b")), (16.0, 0.0, 16.0, 20.0));
        assert_eq!(laid.out.lines[0].fragments[1].x, 32.0);
        // A margin box of negative height: its ascent -15 px and its
        // descent 5 px grow no line.
        let laid = Laid::new(
            "<p>ab <span id=b>x</span> cd",
            "#b{display:inline-block;margin-top:-30px}",
            200.0,
        );
        let holding = &laid.out.lines[0];
        assert_eq!((holding.height, holding.baseline), (20.0, 15.0));
        assert_eq!(rect(laid.border("b")), (24.0, 0.0, 8.0, 20.0));
        assert_eq!(laid.placeholder("b").1, laid.border("b"));
        let laid = Laid::new(
            "<p>ab <span id=b></span> cd",
            "#b{display:inline-block;margin-bottom:-10px}",
            200.0,
        );
        let holding = &laid.out.lines[0];
        assert_eq!((holding.height, holding.baseline), (20.0, 15.0));
        assert_eq!(rect(laid.border("b")), (24.0, 25.0, 0.0, 0.0));
    }

    /// It moves whole to the next line where it does not fit, stands alone
    /// on one where it is wider, and stays on one that does not wrap.
    #[test]
    fn it_wraps_whole_where_its_parent_wraps() {
        let laid = Laid::new("<p>aaaa bbbb <span id=b>cc dd</span> ee", IB, 100.0);
        assert_eq!(
            laid.lines(),
            vec![
                (0.0, 0.0, "aaaa bbbb".into()),
                (20.0, 0.0, "[b] ee".into()),
                (20.0, 0.0, "cc dd".into()),
            ]
        );
        assert_eq!(rect(laid.border("b")), (0.0, 20.0, 40.0, 20.0));
        let laid = Laid::new(
            "<p>aa <span id=b>cc</span> ee",
            "#b{display:inline-block;width:150px}",
            100.0,
        );
        assert_eq!(
            laid.lines(),
            vec![
                (0.0, 0.0, "aa".into()),
                (20.0, 0.0, "[b]".into()),
                (20.0, 0.0, "cc".into()),
                (40.0, 0.0, "ee".into()),
            ]
        );
        assert_eq!(rect(laid.border("b")), (0.0, 20.0, 150.0, 20.0));
        let laid = Laid::new(
            "<p style=white-space:nowrap>aaaa bbbb <span id=b>cc dd</span> ee",
            IB,
            100.0,
        );
        assert_eq!(
            laid.lines(),
            vec![
                (0.0, 0.0, "aaaa bbbb [b] ee".into()),
                (0.0, 80.0, "cc dd".into()),
            ]
        );
        assert_eq!(laid.out.lines[0].width, 144.0);
        // Its parent's white space, not its own, breaks around it.
        let laid = Laid::new(
            "<p style=white-space:nowrap>aaaa bbbb <span id=b \
             style=white-space:normal>cc dd</span> ee",
            IB,
            100.0,
        );
        assert_eq!(laid.lines()[0], (0.0, 0.0, "aaaa bbbb [b] ee".into()));
    }

    /// Collapsible spaces around it collapse to one each side; inside it
    /// they collapse at its edges as at a block's.
    #[test]
    fn white_space_around_and_inside_it() {
        let laid = Laid::new("<p>ab   <span id=b>  cd  </span>   ef", IB, 200.0);
        assert_eq!(rect(laid.border("b")), (24.0, 0.0, 16.0, 20.0));
        assert_eq!(
            laid.lines(),
            vec![(0.0, 0.0, "ab [b] ef".into()), (0.0, 24.0, "cd".into())]
        );
        assert_eq!(laid.out.lines[0].fragments[1].x, 40.0);
    }

    /// text-align moves its line, and it and its lines with it.
    #[test]
    fn text_align_moves_it_with_its_line() {
        for (align, shift) in [("center", 30.0), ("right", 60.0)] {
            let laid = Laid::new(
                &format!("<p style=text-align:{align}>ab <span id=b>cd</span>"),
                IB,
                100.0,
            );
            assert_eq!(rect(laid.border("b")), (shift + 24.0, 0.0, 16.0, 20.0));
            assert_eq!(laid.lines()[1], (0.0, shift + 24.0, "cd".into()));
            assert_eq!(laid.placeholder("b").1, laid.border("b"));
        }
    }

    /// It roots a formatting context, which holds its floats; an outer
    /// float shortens the line holding it.
    #[test]
    fn it_holds_its_floats_and_sits_beside_outer_ones() {
        let laid = Laid::new(
            "<p>ab <span id=b><span id=f></span>cd</span>",
            "#b{display:inline-block}#f{float:left;width:10px;height:30px}",
            200.0,
        );
        assert_eq!(rect(laid.border("b")), (24.0, 0.0, 26.0, 30.0));
        assert_eq!(rect(laid.border("f")), (24.0, 0.0, 10.0, 30.0));
        assert_eq!(
            laid.lines(),
            vec![(0.0, 0.0, "ab [b]".into()), (0.0, 34.0, "cd".into())]
        );
        assert_eq!(laid.out.lines[0].height, 30.0);
        let laid = Laid::new(
            "<p><span id=f></span>ab <span id=b>cd</span>",
            "#b{display:inline-block}#f{float:left;width:30px;height:50px}",
            200.0,
        );
        assert_eq!(rect(laid.border("b")), (54.0, 0.0, 16.0, 20.0));
        assert_eq!(laid.lines()[0], (0.0, 30.0, "ab [b]".into()));
    }

    /// One inside another: each laid apart in its holder's sequence, its
    /// lines after the line holding it.
    #[test]
    fn nested_inline_blocks() {
        let laid = Laid::new(
            "<p>ab <span id=o>cd <span id=i>ef</span> gh</span> ij",
            "#o,#i{display:inline-block}",
            200.0,
        );
        assert_eq!(rect(laid.border("o")), (24.0, 0.0, 64.0, 20.0));
        assert_eq!(rect(laid.border("i")), (48.0, 0.0, 16.0, 20.0));
        assert_eq!(
            laid.lines(),
            vec![
                (0.0, 0.0, "ab [o] ij".into()),
                (0.0, 24.0, "cd [i] gh".into()),
                (0.0, 48.0, "ef".into()),
            ]
        );
    }

    /// In a table cell: measured whole, a wrap opportunity each side; the
    /// cell's baseline is the line holding it.
    #[test]
    fn in_a_cell_it_is_measured_and_aligns_the_row() {
        let css = "#b{display:inline-block}table{border-spacing:0}";
        let laid = Laid::new(
            "<table><tr><td id=c>ab <span id=b>cd ef</span></table>",
            css,
            200.0,
        );
        assert_eq!(laid.border("c").width, 64.0);
        let laid = Laid::new(
            "<table style=width:1px><tr><td id=c>ab <span id=b>cd ef</span></table>",
            css,
            200.0,
        );
        assert_eq!(laid.border("c").width, 16.0);
        assert_eq!(rect(laid.border("b")), (0.0, 20.0, 16.0, 40.0));
        // Baseline-aligned beside a cell led by an inline-block of two
        // lines: its baseline is the line holding it, 35 px down.
        let laid = Laid::new(
            "<table><tr><td id=x>x<td><span id=b>cd<br>ef</span> gh</table>",
            "#b{display:inline-block}td{vertical-align:baseline}table{border-spacing:0}",
            200.0,
        );
        let x = laid
            .lines()
            .into_iter()
            .find(|(_, _, text)| text == "x")
            .unwrap();
        assert_eq!(x.0, 20.0);
        assert_eq!(laid.border("b").y, 0.0);
    }

    /// A float's shrink-to-fit width counts it whole, its own min- and
    /// max-content widths; in a run that does not wrap, its least is part
    /// of the word around it.
    #[test]
    fn a_float_shrinks_to_fit_around_it() {
        let css = "#f{float:left}#b{display:inline-block}";
        let html = "<div id=f>ab <span id=b>cd ef</span></div>";
        assert_eq!(Laid::new(html, css, 200.0).border("f").width, 64.0);
        assert_eq!(Laid::new(html, css, 30.0).border("f").width, 30.0);
        assert_eq!(Laid::new(html, css, 10.0).border("f").width, 16.0);
        let html = "<div id=f style=white-space:nowrap>ab <span id=b \
                    style=white-space:normal>cd ef</span> gh</div>";
        assert_eq!(Laid::new(html, css, 200.0).border("f").width, 88.0);
        assert_eq!(Laid::new(html, css, 10.0).border("f").width, 64.0);
        // Where its parent wraps, a wrap opportunity with no space.
        let html = "<div id=f>ab<span id=b>cd ef</span></div>";
        assert_eq!(Laid::new(html, css, 10.0).border("f").width, 16.0);
    }

    /// An outside marker waiting for its item's first line takes the line
    /// holding the inline-block, not the inline-block's own; a marker in
    /// it moves with its line.
    #[test]
    fn outside_markers_take_the_line_holding_it() {
        let laid = Laid::new(
            "<ul><li>ab <span id=b>cd<ul><li>x</ul></span> ef</ul>",
            "#b{display:inline-block}li{list-style-position:outside}",
            200.0,
        );
        assert_eq!(
            laid.lines()
                .into_iter()
                .map(|(_, _, t)| t)
                .collect::<Vec<_>>(),
            ["ab [b] ef", "cd", "x"]
        );
        let markers = &laid.out.markers;
        assert_eq!(markers.len(), 2);
        assert_eq!(markers[0].line, Some(0));
        assert_eq!(markers[1].line, Some(2));
        for marker in markers.iter() {
            let line = &laid.out.lines[marker.line.unwrap() as usize];
            assert_eq!(marker.baseline, line.y + line.baseline);
        }
        assert_eq!(markers[1].x + markers[1].width, 24.0);
    }

    /// visibility:hidden keeps its geometry.
    #[test]
    fn a_hidden_one_keeps_its_geometry() {
        let html = "<p>ab <span id=b>cd ef</span> gh";
        let shown = Laid::new(html, IB, 200.0);
        let hidden = Laid::new(html, "#b{display:inline-block;visibility:hidden}", 200.0);
        let geometry = |laid: &Laid| {
            laid.out
                .boxes
                .iter()
                .map(|g| (g.border, g.content))
                .collect::<Vec<_>>()
        };
        assert_eq!(geometry(&shown), geometry(&hidden));
        assert_eq!(shown.lines(), hidden.lines());
    }

    /// A windowed layout equals the filtered whole one, with inline-blocks
    /// above, below and across the window, some with list markers and
    /// floats in them.
    #[test]
    fn windowed_layouts_equal_filtered_whole_ones() {
        let mut html = String::new();
        for n in 0..40 {
            html.push_str(&format!(
                "<p>word{n} word <span class=b style=height:{h}px>in it<br>and on</span> \
                 more words here to wrap <span class=b>x</span> ok",
                h = 10 + (n * 7) % 90
            ));
            if n % 6 == 0 {
                html.push_str(
                    "<p>a list <span class=b><ol><li>in<li>side</ol>its words</span> after",
                );
            }
            if n % 5 == 0 {
                html.push_str(
                    "<p>with <span class=b><span class=f>float</span>beside it</span> \
                     and <span class=b>nested <span class=b>in<br>it</span> too</span> end",
                );
            }
        }
        let doc = td_html::document::parse(&html).unwrap();
        let css = sheets(
            ".b{display:inline-block;padding:2px}.f{float:right;width:30px}\
             li{list-style-position:outside}",
        );
        let styled = StyledDocument::new(&doc, &css, html.len(), Limits::default()).unwrap();
        let request = Request::new(200.0, 600.0);
        let full = layout(&styled, &mut Metrics, &request).unwrap();
        let mut last = 0;
        for marker in full.markers.iter() {
            let at = marker.line.unwrap() as usize;
            let line = &full.lines[at];
            assert_eq!(marker.baseline, line.y + line.baseline);
            assert!(at >= last);
            last = at;
        }
        assert!(full.markers.len() >= 10);
        let tall = full.height;
        for window in [
            0.0..100.0,
            150.0..400.0,
            380.0..390.0,
            tall / 2.0..tall / 2.0 + 37.0,
            tall - 50.0..tall + 50.0,
            tall + 1000.0..tall + 1500.0,
        ] {
            let mut asked = request.clone();
            asked.window = Some(window.clone());
            let subset = layout(&styled, &mut Metrics, &asked).unwrap();
            let kept = |y: f64, h: f64| y + h > window.start && y < window.end;
            assert_eq!(
                subset.lines.iter().collect::<Vec<_>>(),
                full.lines
                    .iter()
                    .filter(|l| kept(l.y, l.height))
                    .collect::<Vec<_>>(),
                "{window:?}"
            );
            assert_eq!(subset.boxes, full.boxes, "{window:?}");
            assert_eq!(subset.height, full.height);
            assert_eq!(subset.overflow, full.overflow);
            assert_eq!(subset.line_count, full.line_count);
            assert_eq!(
                subset
                    .markers
                    .iter()
                    .map(|m| (m.x, m.y, m.line.map(|l| subset.lines[l as usize].y)))
                    .collect::<Vec<_>>(),
                full.markers
                    .iter()
                    .filter(|m| kept(m.y, m.height))
                    .map(|m| (m.x, m.y, m.line.map(|l| full.lines[l as usize].y)))
                    .collect::<Vec<_>>(),
            );
        }
    }

    /// A line cut at `line_scalars`, or holding that many items, ends
    /// before an inline-block rather than dropping it: its box and lines
    /// are placed.
    #[test]
    fn a_cut_line_ends_before_it_rather_than_dropping_it() {
        let limits = Limits {
            line_scalars: 4,
            ..Limits::default()
        };
        let laid = Laid::with(
            "<p style=white-space:nowrap>abcdefgh <span id=b>cd</span> ij<span id=c>k</span>",
            "#b,#c{display:inline-block}",
            200.0,
            limits,
        );
        assert_eq!(
            laid.lines(),
            vec![
                (0.0, 0.0, "abcd".into()),
                (20.0, 0.0, "[b] ij".into()),
                (20.0, 0.0, "cd".into()),
                (40.0, 0.0, "[c]".into()),
                (40.0, 0.0, "k".into()),
            ]
        );
        assert_eq!(rect(laid.border("b")), (0.0, 20.0, 16.0, 20.0));
        assert_eq!(rect(laid.border("c")), (0.0, 40.0, 8.0, 20.0));
        assert_eq!(laid.out.cuts.lines, 1);
    }

    /// Nesting past the depth limit is refused by name; nested auto-width
    /// inline-blocks each measure their content, work that is charged.
    #[test]
    fn depth_and_work_are_bounded() {
        let nest = |d: usize| {
            format!(
                "<p>{}x{}",
                "<span class=b>a ".repeat(d),
                "</span>".repeat(d)
            )
        };
        let css = sheets(".b{display:inline-block}");
        let work = |d: usize| {
            let html = nest(d);
            let doc = td_html::document::parse(&html).unwrap();
            let styled = StyledDocument::new(&doc, &css, html.len(), Limits::default()).unwrap();
            layout(&styled, &mut Metrics, &Request::new(400.0, 600.0))
                .unwrap()
                .work
        };
        // Each level measures all below it: more than linear.
        let (ten, twenty) = (work(10), work(20));
        assert!(twenty > 3 * ten, "{ten} {twenty}");
        // Laid no deeper than its boxes, which are refused first.
        let limits = Limits {
            depth: 44,
            ..Limits::default()
        };
        let html = nest(40);
        let doc = td_html::document::parse(&html).unwrap();
        let styled = StyledDocument::new(&doc, &css, html.len(), limits).unwrap();
        assert!(layout(&styled, &mut Metrics, &Request::new(400.0, 600.0)).is_ok());
        let html = nest(41);
        let doc = td_html::document::parse(&html).unwrap();
        assert!(matches!(
            StyledDocument::new(&doc, &css, html.len(), limits),
            Err(Error::Limit("MAX_DEPTH"))
        ));
        let limits = Limits {
            work: ten,
            ..Limits::default()
        };
        let html = nest(20);
        let doc = td_html::document::parse(&html).unwrap();
        let styled = StyledDocument::new(&doc, &css, html.len(), limits).unwrap();
        assert!(matches!(
            layout(&styled, &mut Metrics, &Request::new(400.0, 600.0)),
            Err(Error::Limit("MAX_LAYOUT_WORK"))
        ));
    }

    /// What is an inline-block: a block box whose display is inline-block,
    /// not an image, not the root, and not a float, which td-css
    /// blockifies.
    #[test]
    fn what_is_an_inline_block() {
        let styled_of = |html: &str, css: &str| {
            let doc = td_html::document::parse(html).unwrap();
            let styled =
                StyledDocument::new(&doc, &sheets(css), html.len(), Limits::default()).unwrap();
            (
                styled.has_inline_blocks(),
                styled.has_floats(),
                styled.has_nested_lines(),
            )
        };
        assert_eq!(styled_of("<p>a<span>b</span>", ""), (false, false, false));
        assert_eq!(styled_of("<p>a<span>b</span>", IB), (false, false, false));
        assert_eq!(
            styled_of("<p>a<span id=b>b</span>", IB),
            (true, false, true)
        );
        assert_eq!(
            styled_of("<p>a<img>", "img{display:inline-block}"),
            (false, false, false)
        );
        assert_eq!(
            styled_of("<p>a", "html{display:inline-block}"),
            (false, false, false)
        );
        assert_eq!(
            styled_of(
                "<p>a<span>b</span>",
                "span{display:inline-block;float:left}"
            ),
            (false, true, true)
        );
        // Laid as a float, not in the line.
        let laid = Laid::new(
            "<p>ab <span id=b>cd</span> ef",
            "#b{display:inline-block;float:right}",
            200.0,
        );
        assert_eq!(rect(laid.border("b")), (184.0, 0.0, 16.0, 20.0));
        assert!(laid.out.lines.iter().all(|l| l.replaced.is_empty()));
        // A text page with one is not one `text::fit` counts.
        let html = "<!doctype html><plaintext>a\nb";
        let doc = td_html::document::parse(html).unwrap();
        let css = sheets("plaintext{display:inline-block;white-space:pre-wrap}");
        let styled = StyledDocument::new(&doc, &css, html.len(), Limits::default()).unwrap();
        assert!(styled.has_inline_blocks());
        assert!(matches!(
            crate::text::fit(&styled, &mut Metrics, 100.0, 10, None),
            Err(Error::Invalid)
        ));
        let html = "<p>ab <span id=b>cd</span>";
        let laid = Laid::new(html, IB, 200.0);
        let css = sheets(IB);
        let styled = StyledDocument::new(&laid.doc, &css, html.len(), Limits::default()).unwrap();
        let ib = laid.geometry("b");
        assert!(styled.is_inline_block(ib));
        assert!(!styled.is_float(ib));
        let marked = laid.out.boxes.iter().filter(|g| styled.is_inline_block(g));
        assert_eq!(marked.count(), 1);
    }

    /// Placed in flow: a relative offset on its holder moves its box and
    /// lines once, with the line holding it.
    #[test]
    fn a_relative_offset_moves_it_once() {
        let laid = Laid::new(
            "<div style=position:relative;left:3.5px>a <span id=b>x</span></div>",
            IB,
            200.0,
        );
        assert_eq!(rect(laid.border("b")), (19.5, 0.0, 8.0, 20.0));
        assert_eq!(laid.placeholder("b").1, laid.border("b"));
        assert_eq!(laid.lines()[1], (0.0, 19.5, "x".into()));
        // Its own offset moves its box, its lines and its placeholder,
        // which is its border box as drawn.
        let laid = Laid::new(
            "<p>ab <span id=b>x</span> cd",
            "#b{display:inline-block;position:relative;top:50px;left:20px}",
            200.0,
        );
        assert_eq!(rect(laid.border("b")), (44.0, 50.0, 8.0, 20.0));
        assert_eq!(laid.placeholder("b").1, laid.border("b"));
        assert_eq!(laid.lines()[1], (50.0, 44.0, "x".into()));
        assert_eq!(laid.out.lines[0].fragments[1].x, 32.0);
    }
}
