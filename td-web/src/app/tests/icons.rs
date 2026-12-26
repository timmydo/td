//! Tab chrome, request policy and the renderer's size checks.
use super::*;

const PAGE: &str = "https://example.org/";
const ICON: &str = "https://example.org/i.png";
const HTML: (&str, &str) = ("content-type", "text/html; charset=utf-8");
const LINK: &str = "<link rel=icon href=/i.png><title>News</title>";

#[test]
fn icons_follow_pinned_and_active_pages_at_both_scales() {
    for scale in [1, 2] {
        let table = Arc::new(
            Table::default()
                .reply(
                    PAGE,
                    200,
                    &[HTML, ("set-cookie", "key=one; Secure")],
                    br#"<base href=/assets/><link rel="shortcut ICON" href="../i.png">
                <link rel=icon href=/second.png><title>News</title><p>Top</p>"#,
                )
                .reply(
                    ICON,
                    200,
                    &[
                        ("content-type", "image/png"),
                        ("set-cookie", "icon=two; Secure"),
                    ],
                    &png(32, 32, [11, 33, 99]),
                )
                .page("https://example.org/b", "text/html", "<title>Other</title>"),
        );
        let mut app = app_at(table.clone(), scale);
        app.script = false;
        typed(&mut app, "example.org");
        pictured(&mut app);
        assert_eq!(table.urls(), [PAGE, ICON]);
        let req = asks(&table, "i.png")[0].1;
        assert!(req.public && req.deadline.is_some());
        assert_eq!(req.limit, 64 << 10);
        assert_eq!(table.cookies.lock().unwrap()[1].1, "");
        assert!(fits(&app).is_empty());
        app.tabs.toggle_pin();
        key(&mut app, "C-t");
        typed(&mut app, "example.org/b");
        assert_eq!(table.cookies.lock().unwrap()[2].1, "key=one");
        assert!(app.tab_icon(0).is_some() && app.tab_icon(1).is_none());
        assert!(framed_text(&mut app).contains("*News"));
        let strip = app.strip().unwrap();
        let icon = strip.icon(0).unwrap();
        let close = strip.close(0).unwrap();
        assert_eq!(strip.hit(icon.x, icon.y), Some(TabHit::Select(0)));
        assert_eq!(strip.hit(close.x, close.y), Some(TabHit::Close(0)));
        assert_eq!(icon.width, 16 * u32::from(scale));
        for active in [1, 0] {
            let pixels = window_pixels(&mut app);
            assert_eq!(pixel(&app, &pixels, (icon.x, icon.y)), [99, 33, 11, 255]);
            assert_eq!(app.tabs.active(), active);
            if active == 1 {
                app.mouse(PointerPhase::Press, (icon.x, icon.y), false);
                app.mouse(PointerPhase::Release, (icon.x, icon.y), false);
                settle(&mut app);
            }
        }
        assert_eq!(asks(&table, "i.png").len(), 1);
        key(&mut app, "C-2");
        settle(&mut app);
        app.redraw = false;
        assert!(app.evict_kept(usize::MAX));
        assert!(app.tab_icon(0).is_none());
        assert!(app.needs_redraw());
    }
}

#[test]
fn icon_geometry_leaves_room_for_title_and_close_even_when_clipped() {
    let area = surface(160);
    for y in [-1, area.height as i64 - 1, area.height as i64] {
        let strip = Strip::new(area, y, 0, 1).unwrap();
        assert_eq!(strip.title_columns(0, true), None);
    }
    for width in [20, 43, 44, 100, 139, 160] {
        let strip = Strip::new(surface(width), 24, 1, 2).unwrap();
        let icon = strip.icon(1);
        assert_eq!(icon.is_some(), width >= 44);
        let close = strip.close(1).unwrap();
        assert_eq!(
            strip.hit(close.x, 25),
            (width > 136).then_some(TabHit::Close(1))
        );
        let mut glyphs = vec![];
        strip.emit_with_icons(
            [("First", false, true), ("Headlines and more", true, true)],
            surface(width).bounds(),
            &mut |d| {
                if let Primitive::Glyph { x, scalar, .. } = d.primitive {
                    glyphs.push((x, scalar, d.clip))
                }
            },
        );
        let (x, scalar, _) = glyphs[0];
        assert_eq!(scalar, '*');
        assert_eq!(x, if icon.is_some() { 28 } else { 8 });
        for (x, _, clip) in glyphs {
            if x < close.x {
                assert!(clip.x + i64::from(clip.width) <= close.x);
            }
        }
    }
}

#[test]
fn icons_use_scripted_image_policy_even_without_an_img_element() {
    for permit in [true, false] {
        let csp = if permit {
            "img-src 'self'"
        } else {
            "img-src 'none'"
        };
        let page = format!("{LINK}<script>document.title='JS'</script>");
        let table = Arc::new(
            Table::default()
                .reply(
                    PAGE,
                    200,
                    &[HTML, ("content-security-policy", csp)],
                    page.as_bytes(),
                )
                .picture(ICON, &png(8, 8, [4, 8, 16])),
        );
        let mut app = app_over(table.clone());
        app.script = true;
        typed(&mut app, "example.org");
        pictured(&mut app);
        assert!(app.current.doc.script.is_some());
        assert_eq!(app.tab_icon(0).is_some(), permit);
        assert_eq!(asks(&table, "i.png").len(), usize::from(permit));
        // One that is refused spends none of the page's requests.
        let pictures = app.current.pictures.as_ref().unwrap();
        let left = 64 - usize::from(permit);
        assert_eq!(pictures.attempts_left(), Some(left));
    }
}

#[test]
fn icon_selection_and_redirects_keep_requests_local_and_blockable() {
    for (body, block, asked) in [
        (LINK, false, true),
        (LINK, true, false),
        ("<p>no implicit default", false, false),
        (
            "<link rel=icon href=http://example.org/i.png>",
            false,
            false,
        ),
        (
            "<link rel=icon href=https://example.org:444/i.png>",
            false,
            false,
        ),
        (
            "<base href=https://other.example/><link rel=icon href=/i.png>",
            false,
            false,
        ),
        (
            "<link rel=icon type=image/svg+xml href=/i.png>",
            false,
            false,
        ),
        (
            "<template><link rel=icon href=/i.png></template>",
            false,
            false,
        ),
    ] {
        let table = Arc::new(
            Table::default()
                .page(PAGE, "text/html", body)
                .redirect(ICON, "/other.png"),
        );
        let mut app = if block {
            blocking_app(&table, "||example.org/i.png$image\n")
        } else {
            app_over(table.clone())
        };
        typed(&mut app, "example.org");
        pictured(&mut app);
        assert!(app.tab_icon(0).is_none());
        assert_eq!(
            table.urls().len(),
            1 + usize::from(asked),
            "{body} {:?}",
            table.urls()
        );
        slots_free(&app);
    }
}

#[test]
fn icons_reject_incomplete_mislabeled_and_oversized_pictures() {
    for (status, mime, body) in [
        (206, "image/png", png(16, 16, [1, 2, 3])),
        (200, "image/jpeg", png(16, 16, [1, 2, 3])),
        (200, "text/plain", png(16, 16, [1, 2, 3])),
        (200, "image/png", png(8, 16, [1, 2, 3])),
        (200, "image/png", png_claiming(257, 257)),
        (200, "image/png", vec![0; 65537]),
    ] {
        let table = Arc::new(Table::default().page(PAGE, "text/html", LINK).reply(
            ICON,
            status,
            &[("content-type", mime)],
            &body,
        ));
        let mut app = app_over(table.clone());
        typed(&mut app, "example.org");
        pictured(&mut app);
        assert_eq!(table.urls(), [PAGE, ICON]);
        assert!(app.tab_icon(0).is_none());
        slots_free(&app);
    }
}

#[test]
fn icon_does_not_supply_the_same_url_to_style_or_change_page_counts() {
    let markup = format!("{LINK}<p style='background-image:url(/i.png)'>Label</p>");
    let table = Arc::new(
        Table::default()
            .page(PAGE, "text/html", &markup)
            .picture(ICON, &png(32, 32, [1, 20, 144])),
    );
    let mut app = app_over(table.clone());
    app.script = false;
    typed(&mut app, "example.org");
    pictured(&mut app);
    assert_eq!(asks(&table, "i.png").len(), 2);
    assert!(app.tab_icon(0).is_some());
    let count = app
        .current
        .pictures
        .as_ref()
        .unwrap()
        .count(|_| true, |_| true);
    assert_eq!((count.shown, count.of), (1, 1));
}

#[test]
fn an_icon_arriving_while_parked_redraws_without_restoring_the_page() {
    let table = Table::default()
        .page(PAGE, "text/html", LINK)
        .picture(ICON, &png(16, 16, [4, 8, 16]));
    let (gate, release) = gate(table, &[ICON]);
    let mut app = app_over(gate.clone());
    typed(&mut app, "example.org");
    asked(&mut app, &gate, ICON);
    key(&mut app, "C-t");
    app.redraw = false;
    release.send(()).unwrap();
    let deadline = Instant::now() + WAIT;
    let pictures = app
        .tabs
        .iter()
        .next()
        .unwrap()
        .unwrap()
        .kept
        .as_ref()
        .unwrap()
        .page
        .pictures
        .as_ref()
        .unwrap();
    while pictures::tests::ready(pictures) == 0 {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(2));
    }
    app.poll(0);
    assert!(app.tab_icon(0).is_some());
    assert_eq!(app.tabs.active(), 1);
    assert!(app.needs_redraw());
    assert!(app
        .tabs
        .iter()
        .next()
        .unwrap()
        .unwrap()
        .kept
        .as_ref()
        .unwrap()
        .page
        .relayout
        .is_none());
}
