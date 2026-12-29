use super::*;

#[test]
fn a_zero_sized_block_is_still_a_scroll_target() {
    for (style, moved) in [("width:0;height:0", true), ("display:none", false)] {
        let (mut app, _) = visit(
            true,
            200,
            HTML,
            &format!(
                r#"<body style="margin:0"><div style="height:2000px"></div>
            <div id=t style="{style}"></div><div style="height:2000px"></div>
            <script>scrollTo(0,100);document.getElementById("t").scrollIntoView();</script>"#
            ),
        );
        done(&mut app);
        let y = app.current.view.y as f64 / app.pane().density();
        assert!(
            (y - if moved { 2000. } else { 0. }).abs() <= 1.,
            "{style}: {y}"
        );
    }
}

#[test]
fn a_scroll_back_after_focus_restores_sticky_geometry_before_paint() {
    use td_js_web::{FocusRequest, ScrollRequest, WindowRequests};
    let (mut app, _) = visit(
        true,
        200,
        HTML,
        r#"<body style="margin:0">
        <div style="position:sticky;top:0;height:30px" id=t>title</div>
        <div style="height:2500px"></div><input id=q><script>void 0</script>"#,
    );
    let q = by_id(&app, "q");
    app.apply_window_requests(WindowRequests {
        focus: Some(FocusRequest::Focus(q, false)),
        scroll: Some(ScrollRequest::To(Some(0.), Some(0.))),
    });
    assert_eq!(app.focused(), Some(q));
    assert_eq!(app.current.view.y, 0);
    let title = app
        .current
        .shown()
        .unwrap()
        .client_box(by_id(&app, "t"), (0., 0.), || Ok::<_, ()>(()))
        .unwrap();
    assert_eq!(title.border.y, 0.);
}

#[test]
fn scrolling_to_a_short_inline_ignores_unrelated_fragments() {
    for target in ["link", "span"] {
        let body = format!(
            r#"{}<a id=link href=/><i>link</i></a><span id=span>span</span>
            <div style="height:2000px"></div>
            <script>document.getElementById("{target}").scrollIntoView();</script>"#,
            "<div>x</div>".repeat(5800)
        );
        let (mut app, _) = visit(true, 200, HTML, &body);
        done(&mut app);
        assert!(app.current.view.y > 0, "{target} {:?}", app.message);
    }
}

#[test]
fn scrolling_to_inline_text_in_a_fixed_box_leaves_the_page_in_place() {
    let (mut app, _) = visit(
        true,
        200,
        HTML,
        r#"<body style="height:3000px"><div style="position:fixed;top:60px">
        <span id=t>fixed</span></div>
        <script>document.getElementById("t").scrollIntoView();</script>"#,
    );
    done(&mut app);
    assert!(!app.current.view.fixed_scrolls);
    assert_eq!(app.current.view.y, 0);
}

#[test]
fn scrolling_to_a_wide_target_aligns_its_left_edge() {
    let (mut app, _) = visit(
        true,
        200,
        HTML,
        r#"<body style="margin:0"><div id=t style="margin-left:30px;width:3000px;height:100px">wide</div>
        <script>document.getElementById("t").scrollIntoView();</script>"#,
    );
    done(&mut app);
    let x = app.current.view.x as f64 / app.pane().density();
    assert!((x - 30.).abs() <= 1., "{x}");
}
