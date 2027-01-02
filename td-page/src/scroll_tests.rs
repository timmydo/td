//! Regression tests for scrolling inside a page.
#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod cases {
    use crate::page::{
        tests::{laid, WANT},
        Laid,
    };
    use crate::paint::{paint, Marks, Scratch};
    use crate::pipeline::tests::measure;
    use crate::view::{Pane, View};
    use td_alloc::Budget;
    use td_draw::{Primitive, Rect};

    fn pane() -> Pane {
        Pane {
            rect: Rect {
                x: 0,
                y: 0,
                width: 400,
                height: 300,
            },
            inset: 0,
            scale: 1,
            zoom: Default::default(),
            line: 20,
        }
    }

    fn ink(page: &Laid) -> String {
        let mut text = String::new();
        let frame = View::default().frame(&pane());
        let painted = paint(
            page,
            &mut measure(WANT),
            &frame,
            frame.pane,
            &Marks::default(),
            &mut Scratch::new_empty(),
            &mut |d| {
                if let Primitive::Glyph { scalar, x, y, .. } = d.primitive {
                    if d.clip.contains(x + 3, y + 8) {
                        text.push(scalar);
                    }
                }
            },
        );
        assert!(!painted.cut);
        text
    }

    fn view() -> View {
        View {
            controls: true,
            ..View::default()
        }
    }

    fn page(html: &str) -> Laid {
        let memory = Budget::new(8 << 20).unwrap();
        laid(html).with_box_scrolling(&memory, &[], None).unwrap()
    }

    fn move_box(page: &mut Laid, id: &str, x: f64, y: f64) {
        let at = page.geometry_of(page.tree().target(id).unwrap()).unwrap();
        assert!(page.scroll_box(at, x, y));
    }

    const LINKS: &str = "<body style=margin:0>\
        <div id=port style='width:120px;height:30px;overflow:auto'>\
        <div style='height:40px'><a href=/one>one</a></div>\
        <div style='height:30px'><a href=/two>two</a></div></div>";

    #[test]
    fn background_bands_filter_before_coalescing_shared_styles() {
        let laid = page(
            "<style>body{margin:0}.tile{height:60px;background-image:url(tile)}</style>\
            <div class=tile></div><div class=tile></div><div class=tile></div>",
        );
        let mut hits = 0;
        laid.background_urls_in(70., 110., |_, _, url| {
            assert_eq!(url, "tile");
            hits += 1;
            true
        });
        assert_eq!(hits, 1);
    }

    #[test]
    fn picture_rects_and_backgrounds_follow_inner_scrolling() {
        let mut page = page(
            "<body style='margin:0;background-image:url(canvas)'>\
          <div id=port style='height:70px;overflow:auto'>\
          <div style='height:180px'></div>\
          <div style='height:30px;background-image:url(inside)'>\
          <img id=i src=i width=16 height=12></div>\
          <img id=b style='display:block' src=b width=16 height=12>\
          <div style='height:100px'></div></div>\
          <div style='position:fixed;top:9px;width:50px;height:32px;background-image:url(pin)'>\
          <img id=f src=f width=16 height=12></div>",
        );
        let urls = |p: &Laid| {
            let mut found = Vec::new();
            p.background_urls_in(0., 70., |_, _, url| {
                found.push(url.to_string());
                true
            });
            found.sort();
            found
        };
        let row = |p: &Laid, name| {
            let node = p.tree().target(name).unwrap();
            let (_, rect, pinned) = p.replaced_rects().find(|&(n, ..)| n == node).unwrap();
            (rect.y, pinned)
        };
        assert_eq!(urls(&page), ["canvas", "pin"]);
        let fixed = row(&page, "f");
        assert!(fixed.1);
        let before = [row(&page, "i"), row(&page, "b")];
        move_box(&mut page, "port", 0., 180.);
        assert_eq!(urls(&page), ["canvas", "inside", "pin"]);
        assert_eq!(row(&page, "f"), fixed);
        for (name, (y, pinned)) in ["i", "b"].into_iter().zip(before) {
            assert!(!pinned);
            assert_eq!(row(&page, name), (y - 180., false));
        }
    }

    #[test]
    fn a_sticky_table_header_tracks_its_port_and_stops_at_the_table_end() {
        for part in ["th", "thead tr", "thead", "thead,th", "thead,thead tr,th"] {
            let mut page=page(&format!("<style>body{{margin:0}} table{{border-spacing:0}} th,td{{padding:0;text-align:left;height:32px;width:110px}} {part}{{position:sticky;top:0;background:white}}</style>\
                <div id=port style='height:88px;overflow:auto'><table><thead><tr><th><a href=/head>title</a></th></tr></thead>\
                <tbody>{}</tbody></table><div style='height:500px'></div></div>", "<tr><td><a href=/body>row</a></td></tr>".repeat(12)));
            let hit = |p: &Laid| view().link_at(p, &mut measure(WANT), &pane(), 4, 8);
            assert_eq!(hit(&page), Some(0), "{part} before");
            move_box(&mut page, "port", 0.0, 128.0);
            assert!(ink(&page).contains("title"), "{part}");
            assert_eq!(hit(&page), Some(0), "{part} after");
            move_box(&mut page, "port", 0.0, 450.0);
            assert!(!ink(&page).contains("title"), "{part} end");
            assert_eq!(hit(&page), None, "{part} end");
        }
    }

    #[test]
    fn a_sticky_cell_ignores_table_margins_and_stays_level_with_its_row() {
        for inset in ["left:0", "left:0;top:0"] {
            let mut page=page(&format!("<style>body{{margin:0}} table{{border-spacing:0}} th,td{{padding:0;text-align:left;height:32px;width:110px}} thead{{position:sticky;top:0}} th{{position:sticky;{inset};margin-bottom:90px}}</style>\
                <div id=port style='height:88px;overflow:auto'><table><thead id=row><tr><th id=cell>title</th></tr></thead>\
                <tbody>{}</tbody></table><div style='height:500px'></div></div>", "<tr><td>row</td></tr>".repeat(12)));
            move_box(&mut page, "port", 0., 365.);
            let offset = |id: &str| {
                page.motion(page.geometry_of(page.tree().target(id).unwrap()))
                    .1
            };
            assert_eq!(offset("row"), 0.0);
            assert_eq!(offset("cell"), offset("row"), "{inset}");
        }
    }

    #[test]
    fn table_overflow_does_not_intercept_sticky_headers() {
        let mut page=page(&format!("<style>body{{margin:0}} table{{overflow:hidden;border-spacing:0}} tr{{overflow:auto}} th,td{{padding:0;text-align:left;height:32px;width:110px}} th{{position:sticky;top:0}}</style>\
            <div id=port style='height:88px;overflow:auto'><table><thead><tr><th>title</th></tr></thead>\
            <tbody>{}</tbody></table></div>", "<tr><td>row</td></tr>".repeat(12)));
        move_box(&mut page, "port", 0., 128.);
        assert!(ink(&page).contains("title"));
    }

    #[test]
    fn a_sticky_footer_does_not_report_the_end_of_the_page() {
        let page = page(
            "<body style=margin:0><div style='height:600px'>top</div>\
            <div style='position:sticky;bottom:0;height:32px'>footer</div>",
        );
        assert!(ink(&page).contains("footer"));
        assert_eq!(view().bottom(&page, &pane()), (1, 2));
    }

    #[test]
    fn sticky_insets_are_measured_from_the_inner_port_on_both_axes() {
        let mut page=page("<body style=margin:0><div id=port style='height:84px;width:150px;overflow:auto'>\
            <div style='height:450px;width:680px'><div style='height:26px;width:80px;position:sticky;top:10%;left:20px;background:white'>\
            <a href=/sticky>sticky</a></div></div></div>");
        move_box(&mut page, "port", 300.0, 180.0);
        assert_eq!(ink(&page), "sticky");
        for (x, y, link) in [(24, 16, Some(0)), (4, 16, None), (24, 1, None)] {
            assert_eq!(
                view().link_at(&page, &mut measure(WANT), &pane(), x, y),
                link
            );
        }
        let saved = page.box_positions(&Budget::new(8192).unwrap()).unwrap();
        assert_eq!(saved.len(), 1);
        assert_eq!((saved[0].x, saved[0].y), (300.0, 180.0));
    }

    #[test]
    fn element_scroll_skips_generated_boxes() {
        let mut page = page(
            "<style>div::before {content:'wide text';display:block;width:8px;height:4px;overflow:auto}</style><div></div>",
        );
        let at = page
            .painted()
            .iter()
            .copied()
            .find(|&at| page.geometry(at).unwrap().pseudo.is_some())
            .unwrap();
        assert!(page.scroll_box(at, 0., 10.));
        assert!(page.take_element_scroll().is_none());
    }

    #[test]
    fn element_scroll_keeps_only_moved_offsets_and_drains_changes_once() {
        let mut page = page(
            "<style>div{height:20px;overflow:auto}p{height:200px}</style>
            <div id=a><p></p></div><div id=b><p></p></div><div id=c><p></p></div>",
        );
        let [a, b, c] = ["a", "b", "c"].map(|id| page.tree().target(id).unwrap());
        let budget = Budget::new(1 << 20).unwrap();
        for id in ["a", "b", "c", "a"] {
            move_box(&mut page, id, 0., 12.);
        }
        let mut changed = Vec::new();
        while let Some(id) = page.take_element_scroll() {
            changed.push(id);
        }
        assert_eq!(changed.len(), 3);
        assert!([a, b, c].iter().all(|id| changed.contains(id)));
        assert_eq!(page.element_scroll(a).unwrap().0.y, 24.);
        for (id, left) in [("b", 2), ("c", 1), ("a", 0)] {
            move_box(&mut page, id, 0., -200.);
            let saved = page.box_positions(&budget).unwrap();
            assert_eq!(saved.len(), left);
            let restored = page.with_box_scrolling(&budget, &saved, None).unwrap();
            assert_eq!(restored.box_positions(&budget).unwrap().len(), left);
            assert_eq!(
                restored.element_scroll(a).unwrap().0.y,
                if left == 0 { 0. } else { 24. }
            );
        }
        move_box(&mut page, "a", 0., 10.);
        assert_eq!(page.box_positions(&budget).unwrap()[0].y, 10.);
    }

    #[test]
    fn sticky_bottom_is_visible_before_the_port_scrolls() {
        let page = page(
            "<body style=margin:0><div style='height:84px;overflow:scroll'>\
            <div style='height:300px'></div><div style='height:30px;position:sticky;bottom:4px'>\
            <a href=/f>footer</a></div></div>",
        );
        assert_eq!(ink(&page), "footer");
        assert_eq!(
            view().link_at(&page, &mut measure(WANT), &pane(), 4, 58),
            Some(0)
        );
    }

    #[test]
    fn a_sticky_box_with_its_own_scrollbar_moves_its_border_and_children_together() {
        let mut page=page("<body style=margin:0><div id=outer style='height:84px;overflow:auto'>\
            <div id=inner style='height:30px;width:120px;position:sticky;top:0;overflow:auto;background:white'>\
            <div style='height:40px'>first</div><div style='height:30px'><a href=/b>second</a></div></div>\
            <div style='height:400px'></div></div>");
        move_box(&mut page, "inner", 0.0, 40.0);
        move_box(&mut page, "outer", 0.0, 200.0);
        assert_eq!(ink(&page), "second");
        assert_eq!(
            view().link_at(&page, &mut measure(WANT), &pane(), 4, 8),
            Some(0)
        );
        assert!(page.thumb_at(&view().frame(&pane()), 119, 26));
    }

    #[test]
    fn revealing_a_visible_sticky_link_does_not_scroll_the_port_to_its_start() {
        let mut page = page(
            "<body style=margin:0><div id=port style='height:80px;overflow:auto'>\
            <div style='height:24px;position:sticky;top:0'><a href=/one>header</a></div>\
            <div style='height:450px'></div></div>",
        );
        let budget = Budget::new(1 << 20).unwrap();
        move_box(&mut page, "port", 0.0, 128.0);
        let place = crate::search::find(&page, "header", &budget).unwrap()[0].start;
        page.reveal_in_boxes(&mut measure(WANT), place);
        let saved = page.box_positions(&budget).unwrap();
        assert_eq!(saved.first().map(|s| s.y), Some(128.0));
    }

    #[test]
    fn revealing_a_sticky_control_keeps_its_position() {
        let mut page = page(
            "<body style=margin:0><div id=port style='height:84px;overflow:auto'>\
            <input id=q style='display:block;position:sticky;top:0;height:24px;width:100px'>\
            <div style='height:450px'></div></div>",
        );
        let node = page.tree().target("q").unwrap();
        move_box(&mut page, "port", 0., 150.);
        page.reveal_element(node);
        let offsets = page.box_positions(&Budget::new(8192).unwrap()).unwrap();
        assert_eq!(offsets.first().map(|p| p.y), Some(150.));
        assert_eq!(
            view()
                .control_at(&page, &mut measure(WANT), &pane(), 4, 8)
                .map(|h| h.node),
            Some(node)
        );
    }

    #[test]
    fn a_fragment_scrolls_to_the_sticky_lines_original_place() {
        let mut page=page("<body style=margin:0><div id=port style='height:84px;overflow:auto'>\
            <div style='height:40px'></div><div style='position:sticky;top:0;height:24px;'>jump</div>\
            <div style='height:450px'></div></div>");
        let budget = Budget::new(1 << 20).unwrap();
        let place = crate::search::find(&page, "jump", &budget).unwrap()[0].start;
        move_box(&mut page, "port", 0., 150.);
        page.reveal_fragment(&mut measure(WANT), place, 10.);
        let offsets = page.box_positions(&budget).unwrap();
        assert_eq!(offsets.first().map(|p| p.y), Some(30.));
    }

    #[test]
    fn sticky_percentage_margins_use_the_width_before_overflow() {
        let mut page=page("<body style=margin:0><div id=port style='width:100px;height:80px;overflow:auto'>\
            <div id=a style='position:sticky;left:0;width:60px;height:24px;margin-right:10%'>head</div>\
            <div style='width:900px;height:32px'></div></div>");
        let at = page.geometry_of(page.tree().target("a").unwrap()).unwrap();
        move_box(&mut page, "port", 800., 0.);
        assert_eq!(page.motion(Some(at)).0, 0.);
    }

    #[test]
    fn sticky_descendants_of_stationary_ports_clips_and_fixed_boxes() {
        for (style, expected) in [
            ("overflow:hidden", 0.),
            ("overflow:auto", 0.),
            ("overflow:clip", -96.),
            ("position:fixed", 0.),
        ] {
            let mut page = page(&format!(
                "<body style=margin:0><div style='height:400px;{style}'>\
                <div id=a style='position:sticky;top:0;height:24px'>heading</div></div>\
                <div style='height:1000px'></div>"
            ));
            let at = page.geometry_of(page.tree().target("a").unwrap()).unwrap();
            page.scroll_viewport((0., 96.));
            assert_eq!(page.motion(Some(at)).1, expected, "{style}");
        }
    }

    #[test]
    fn dragging_past_a_clip_stays_near_its_visible_text() {
        for overflow in ["hidden", "clip", "auto"] {
            let page=page(&format!("<body style=margin:0><div style='height:60px'>heading</div>\
                <div style='width:60px;height:22px;overflow:{overflow}'><div style='height:30px'>middle</div>unseen</div>\
                <div style='height:120px'></div>footer"));
            let memory = Budget::new(4 << 20).unwrap();
            let middle = crate::search::find(&page, "middle", &memory).unwrap()[0].end;
            for (x, y) in [(95, 68), (3, 83)] {
                let (place, item) = view()
                    .spot(&page, &mut measure(WANT), &pane(), x, y)
                    .unwrap();
                assert_eq!(place.node, middle.node, "{overflow} at {x},{y}");
                assert!(item.is_none());
            }
        }
    }

    #[test]
    fn the_rounded_top_row_of_a_thumb_also_masks_clicks() {
        let page = page(&LINKS.replace("width:120px", "width:120px;position:relative;top:0.4px"));
        let frame = view().frame(&pane());
        let port = page
            .geometry_of(page.tree().target("port").unwrap())
            .unwrap();
        assert!(page.thumbs(port, &frame)[1].unwrap().contains(119, 0));
        assert!(page.thumb_at(&frame, 119, 0));
    }

    #[test]
    fn clipped_content_yields_to_selection_below_the_port() {
        let page = page(&format!(
            "{}<div>shown</div>",
            LINKS.replace("40px", "30px")
        ));
        let memory = Budget::new(4 << 20).unwrap();
        let shown = crate::search::find(&page, "shown", &memory).unwrap()[0].start;
        let hit = view()
            .spot(&page, &mut measure(WANT), &pane(), 3, 38)
            .unwrap();
        assert_eq!(hit.0.node, shown.node);
    }

    #[test]
    fn clipped_content_yields_to_an_inline_field_below_the_port() {
        let page = page(&format!(
            "{}<input id=field style='width:80px;height:20px'>",
            LINKS.replace("40px", "30px")
        ));
        let hit = view().control_at(&page, &mut measure(WANT), &pane(), 5, 41);
        assert_eq!(hit.map(|h| h.node), page.tree().target("field"));
    }

    #[test]
    fn the_thumb_of_a_fixed_box_is_above_its_child_background() {
        let page=page("<body style=margin:0><div style='position:fixed;top:0;left:0;width:22px;height:30px;overflow:auto'>\
            <div style='background:red;height:80px'><a href=/one>one</a></div></div>");
        let mut last_fill = None;
        let frame = view().frame(&pane());
        paint(
            &page,
            &mut measure(WANT),
            &frame,
            frame.pane,
            &Marks::default(),
            &mut Scratch::new_empty(),
            &mut |d| {
                if let Primitive::Fill { color, .. } = d.primitive {
                    if d.clip.contains(19, 8) {
                        last_fill = Some(color);
                    }
                }
            },
        );
        assert_eq!(last_fill, Some(td_draw::palette::SELECTED));
        assert_eq!(
            view().link_at(&page, &mut measure(WANT), &pane(), 19, 8),
            None
        );
    }

    #[test]
    fn horizontal_scrolling_reaches_text_behind_an_ellipsis() {
        let mut page=page("<body style=margin:0><div id=port style='width:70px;height:30px;overflow:auto;white-space:nowrap;text-overflow:ellipsis'>abcdefghijklmnopqrstuvend</div>");
        assert!(ink(&page).contains('…'));
        move_box(&mut page, "port", 1000.0, 0.0);
        let text = ink(&page);
        assert!(text.ends_with("end") && !text.contains('…'), "{text}");
    }

    #[test]
    fn a_long_scroller_paints_and_points_into_the_last_chunk() {
        let html = format!(
            "<body style=margin:0><div id=port style='width:100px;height:30px;overflow:auto'>\
            {}<div style='height:30px'><a href=x>last</a></div></div>",
            "<div style='height:30px'>first</div>".repeat(4096)
        );
        let mut page = page(&html);
        move_box(&mut page, "port", 0.0, 4096.0 * 30.0);
        assert_eq!(ink(&page), "last");
        check_visits(&page);
        assert_eq!(
            view().link_at(&page, &mut measure(WANT), &pane(), 3, 8),
            Some(0)
        );
    }

    fn check_visits(page: &Laid) {
        use crate::page::CHUNK;
        for run in [page.layer_lines(0), page.layer_boxes(0)] {
            let visits: usize = run
                .meeting(0.0, 300.0)
                .map(|(i, _)| run.entries(i).count())
                .sum();
            assert!(visits > 0 && visits <= 3 * CHUNK, "{visits}");
        }
    }

    #[test]
    fn a_paint_skips_distant_sibling_scrollers() {
        let html = format!("<body style=margin:0>{}",
            "<div style='width:80px;height:30px;overflow:auto'><div style='height:60px'>x</div></div>".repeat(2049));
        let mut page = page(&html);
        let mut ports = 0;
        for i in 0..page.layout.boxes.len() {
            if page.scroll_box(i as u32, 0.0, 30.0) {
                ports += 1;
            }
        }
        assert_eq!(ports, 2049);
        assert_eq!(ink(&page), "");
        check_visits(&page);
    }

    #[test]
    fn many_nested_scroll_bars_do_not_make_the_whole_page_visible() {
        let html = format!("<body style=margin:0><div id=outer style='width:120px;height:30px;overflow:auto'>{}</div>",
            "<div style='width:80px;height:30px;overflow:auto'><div style='height:60px'>x</div></div>".repeat(1024));
        let mut page = page(&html);
        move_box(&mut page, "outer", 0.0, 15360.0);
        assert_eq!(ink(&page), "x");
        check_visits(&page);
    }

    #[test]
    fn a_reused_node_slot_cannot_inherit_a_scroll_position() {
        use crate::page::tests::laid_tree;
        use crate::tree::Tree;
        use td_html::document::{
            mutable::{Fuel, MutableDocument},
            parse_with_budget, Namespace,
        };
        use td_html::html5::ParseLimits;
        let memory = Budget::new(128 << 20).unwrap();
        let limits = ParseLimits::default();
        let html = "<style>div{height:10px;overflow:auto}</style><body>old";
        let doc = parse_with_budget(html, limits, &memory).unwrap();
        let body = doc
            .nodes()
            .find(|(_, n)| n.element().is_some_and(|e| e.name == "body"))
            .unwrap()
            .0;
        let old = doc.node(body).unwrap().first_child().unwrap();
        let mut live = MutableDocument::new(doc, limits).unwrap();
        let mut fuel = Fuel::new(1000000);
        live.replace_children(body, None, &mut fuel).unwrap();
        live.free(old).unwrap();
        let new = live
            .create_element("div", Namespace::Html, &mut fuel)
            .unwrap();
        live.append_child(body, new, &mut fuel).unwrap();
        let text = live.create_text("label", &mut fuel).unwrap();
        live.append_child(new, text, &mut fuel).unwrap();
        assert_eq!(new.index(), old.index());
        let tree = Tree::from_snapshot(live.snapshot(&memory).unwrap(), &memory).unwrap();
        let base = laid_tree(
            (memory, tree),
            html.len(),
            WANT,
            &mut measure(WANT),
            |_, _| None,
            None,
            None,
        );
        let budget = Budget::new(1 << 20).unwrap();
        let saved = crate::page::BoxPosition {
            node: old,
            pseudo: None,
            x: 0.0,
            y: 10.0,
        };
        let mut view = base.with_box_scrolling(&budget, &[saved], None).unwrap();
        assert!(view.box_positions(&budget).unwrap().is_empty());
        assert!(view.scroll_box(view.geometry_of(new).unwrap(), 0.0, 10.0));
    }

    #[test]
    fn moving_the_view_leaves_copy_and_the_shared_page_intact() {
        let base = laid(LINKS);
        let memory = Budget::new(4 << 20).unwrap();
        let mut view = base.with_box_scrolling(&memory, &[], None).unwrap();
        assert!(core::ptr::eq(&base.layout, &view.layout));
        move_box(&mut view, "port", 0.0, 40.0);
        assert_eq!(ink(&base), "onetwo");
        let (start, end) = crate::text::page_bounds(&view);
        let mut whole = String::new();
        let _ = crate::text::copy(&view, start, end, &mut |s| {
            whole.push_str(s);
            core::ops::ControlFlow::Continue(())
        });
        assert!(whole.contains("one") && whole.contains("two"));
    }

    #[test]
    fn restoring_a_position_uses_node_identity_and_clamps_after_relayout() {
        let mut first = page(LINKS);
        move_box(&mut first, "port", 0.0, 40.0);
        let memory = Budget::new(8 << 20).unwrap();
        let saved = first.box_positions(&memory).unwrap();
        let mut after = laid(&LINKS.replace("40px", "32px"))
            .with_box_scrolling(&memory, &saved, None)
            .unwrap();
        assert_eq!(after.box_positions(&memory).unwrap()[0].y, 32.0);
        assert_eq!(ink(&after), "two");
        let at = after
            .geometry_of(after.tree().target("port").unwrap())
            .unwrap();
        assert!(!after.scroll_box(at, 0.0, 1.0));
        assert!(after.scroll_box(at, 0.0, -100.0));
        assert!(after.box_positions(&memory).unwrap().is_empty());
        assert_eq!(ink(&after), "one");
    }

    #[test]
    fn clipped_links_are_neither_painted_nor_clickable() {
        let page = page(LINKS);
        let mut m = measure(WANT);
        assert_eq!(view().link_at(&page, &mut m, &pane(), 3, 48), None);
        assert_eq!(view().link_at(&page, &mut m, &pane(), 3, 8), Some(0));
        assert_eq!(ink(&page), "one");
        let memory = Budget::new(4 << 20).unwrap();
        assert_eq!(crate::search::find(&page, "two", &memory).unwrap().len(), 1);
    }

    #[test]
    fn moving_content_changes_the_painted_link_and_selected_place() {
        let mut page = page(LINKS);
        let mut m = measure(WANT);
        move_box(&mut page, "port", 0.0, 80.0);
        assert_eq!(ink(&page), "two");
        assert_eq!(view().link_at(&page, &mut m, &pane(), 3, 8), Some(1));
        let (where_, _) = view().spot(&page, &mut m, &pane(), 3, 8).unwrap();
        let memory = Budget::new(4 << 20).unwrap();
        assert_eq!(
            where_.node,
            crate::search::find(&page, "two", &memory).unwrap()[0]
                .start
                .node
        );
    }

    #[test]
    fn a_moved_field_hits_only_where_drawn() {
        let mut page = page("<body style=margin:0><div id=port style='width:100px;height:30px;overflow:auto'>\
            <div style='height:50px'></div><input id=field style='display:block;width:80px;height:20px;padding:0;border:0'></div>");
        let mut m = measure(WANT);
        assert!(view().control_at(&page, &mut m, &pane(), 5, 55).is_none());
        move_box(&mut page, "port", 0.0, 40.0);
        let point = view().control_at(&page, &mut m, &pane(), 5, 15).unwrap();
        assert_eq!(point.node, page.tree().target("field").unwrap());
        assert_eq!((point.x, point.y), (5.0, 5.0));
        assert_eq!(page.control_box(point.node).unwrap().y, 10.0);
    }

    #[test]
    fn nested_offsets_move_the_inner_clip_with_its_parent() {
        let mut page = page("<body style=margin:0><div id=outer style='width:100px;height:30px;overflow:auto'>\
            <div style='height:50px'></div><div id=inner style='width:80px;height:30px;overflow:auto'>\
            <div style='width:150px;height:30px'><a style='display:block;margin-left:70px' href=/x>link</a></div></div></div>");
        assert_eq!(ink(&page), "");
        move_box(&mut page, "outer", 0.0, 50.0);
        move_box(&mut page, "inner", 70.0, 0.0);
        assert_eq!(ink(&page), "link");
        assert_eq!(
            view().link_at(&page, &mut measure(WANT), &pane(), 4, 8),
            Some(0)
        );
    }
    #[test]
    fn distant_thumbs_do_not_cut_a_description_short() {
        let html = format!(
            "<body style=margin:0><pre>{}</pre>{}",
            "abcdefghijklmnopqrstuvwxyz0123456789\n".repeat(42),
            "<div style='height:30px;overflow:auto'><div style='height:60px'>x</div></div>"
                .repeat(1024)
        );
        let page = page(&html);
        let mut pane = pane();
        pane.rect.height = 1350;
        let frame = view().frame(&pane);
        let mut count = 0;
        let painted = crate::paint::paint_described(
            &page,
            &mut measure(WANT),
            &frame,
            frame.pane,
            &Marks::default(),
            &mut Scratch::new_empty(),
            &mut |_| {},
            Some(&mut |_| {
                count += 1;
                true
            }),
        );
        assert!(!painted.cut);
        assert!(!painted.description_cut);
        assert!(count > 1024);
    }

    #[test]
    fn described_links_skip_letters_covered_by_a_scroll_thumb() {
        let page=page("<body style=margin:0><div style='height:60px;width:22px;overflow:auto;white-space:nowrap'>\
            <div style='height:100px'><a href=/one>one</a></div></div>");
        let frame = view().frame(&pane());
        let mut links = Vec::new();
        let painted = crate::paint::paint_described(
            &page,
            &mut measure(WANT),
            &frame,
            frame.pane,
            &Marks::default(),
            &mut Scratch::new_empty(),
            &mut |_| {},
            Some(&mut |glyph| {
                if glyph.link.is_some() {
                    links.push(glyph.at);
                }
                true
            }),
        );
        assert!(!painted.description_cut);
        assert!(!links.is_empty());
        for (x, y) in links {
            assert_eq!(
                view().link_at(&page, &mut measure(WANT), &pane(), x, y),
                Some(0)
            );
        }
    }

    #[test]
    fn an_empty_clip_does_not_supply_a_page_anchor() {
        let page=page("<body style=margin:0><div style='width:0;height:20px;overflow:hidden'>lost</div><div>shown</div>");
        let memory = Budget::new(4 << 20).unwrap();
        let shown = crate::search::find(&page, "shown", &memory).unwrap()[0].start;
        assert_eq!(
            view().anchor(&page, &pane()).unwrap().place.node,
            shown.node
        );
    }

    #[test]
    fn the_thumb_moves_and_masks_the_link_it_covers() {
        let mut page = page(&LINKS.replace("120px", "22px"));
        let thumb = |page: &Laid| {
            let mut thumb = None;
            let frame = view().frame(&pane());
            paint(
                page,
                &mut measure(WANT),
                &frame,
                frame.pane,
                &Marks::default(),
                &mut Scratch::new_empty(),
                &mut |d| {
                    if let Primitive::Fill { color, .. } = d.primitive {
                        if color == td_draw::palette::SELECTED {
                            thumb = Some(d.clip);
                        }
                    }
                },
            );
            thumb.unwrap()
        };
        let top = thumb(&page);
        assert_eq!(top.y, 0);
        assert_eq!(
            view().link_at(&page, &mut measure(WANT), &pane(), 19, 8),
            None
        );
        move_box(&mut page, "port", 0.0, 1000.0);
        let bottom = thumb(&page);
        assert_eq!(bottom.y + i64::from(bottom.height), 30);
        assert!(bottom.y > top.y);
    }

    #[test]
    fn a_refusal_keeps_the_original_accessible() {
        let page = laid(LINKS);
        let tiny = Budget::new(Budget::metadata_bytes()).unwrap();
        assert!(page.with_box_scrolling(&tiny, &[], None).is_err());
        assert_eq!(tiny.used(), tiny.limit());
        assert_eq!(ink(&page), "onetwo");
        assert_eq!(
            view().link_at(&page, &mut measure(WANT), &pane(), 3, 48),
            Some(1)
        );
    }

    #[test]
    fn a_search_place_can_move_an_inner_box_without_laying_out_again() {
        let mut page = page(LINKS);
        let memory = Budget::new(4 << 20).unwrap();
        let hit = crate::search::find(&page, "two", &memory).unwrap()[0];
        let layout = &page.layout as *const _;
        let mut m = measure(WANT);
        page.reveal_in_boxes(&mut m, hit.start);
        assert_eq!(layout, &page.layout as *const _);
        assert_eq!(ink(&page), "two");
        let border = page
            .client_box(page.links()[1].0, (0.0, 0.0), || Ok::<_, ()>(()))
            .unwrap()
            .border;
        assert!(border.y >= 0.0 && border.y + border.height <= 30.0);
    }
}
