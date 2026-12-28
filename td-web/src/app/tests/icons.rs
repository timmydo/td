//! Tab chrome, request policy and the renderer's size checks.
use super::*;

const PAGE: &str = "https://example.org/";
const ICON: &str = "https://example.org/i.png";
const HTML: (&str, &str) = ("content-type", "text/html; charset=utf-8");

const LINK: &str = "<link rel=icon href=/i.png><title>News</title>";

fn ico(entries: &[(u8, u16, &[u8])]) -> Vec<u8> {
    let mut out = vec![0, 0, 1, 0];
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    let mut offset = 6 + 16 * entries.len();
    for &(side, depth, bytes) in entries {
        out.extend_from_slice(&[side, side, 0, 0, 1, 0]);
        out.extend_from_slice(&depth.to_le_bytes());
        out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
        out.extend_from_slice(&(offset as u32).to_le_bytes());
        offset += bytes.len();
    }
    for (_, _, bytes) in entries {
        out.extend_from_slice(bytes);
    }
    out
}

#[test]
fn linked_favicons_take_the_tab_size_from_the_ico_directory() {
    let (small, large) = (png(16, 16, [4, 16, 32]), png(32, 32, [99, 22, 11]));
    let bytes = ico(&[(32, 32, &large), (16, 32, &small)]);
    for mime in ["image/x-icon", "image/vnd.microsoft.icon"] {
        let url = "https://example.org/favicon.ico";
        let body = format!("<link rel='shortcut icon' href='/favicon.ico' type='{mime}'>");
        let table = Arc::new(Table::default().page(PAGE, "text/html", &body).reply(
            url,
            200,
            &[("content-type", mime)],
            &bytes,
        ));
        let mut app = app_over(table.clone());
        typed(&mut app, "example.org");
        pictured(&mut app);
        assert_eq!(table.urls(), [PAGE, url]);
        let icon = app.tab_icon(0).unwrap();
        assert_eq!(icon.pixel(0, 0), Some([32, 16, 4, 255]));
        assert_eq!(table.cookies.lock().unwrap()[1].1, "");
        slots_free(&app);
    }
}

fn bitmap(bits: u8) -> Vec<u8> {
    // Two by two, stored bottom-up with an equally tall mask.
    let mut dib = vec![0; 40];
    dib[0] = 40;
    dib[4] = 2;
    dib[8] = 4;
    dib[12] = 1;
    dib[14] = bits;
    if bits <= 8 {
        dib[32] = 2;
        dib.extend_from_slice(&[8, 10, 16, 0, 4, 6, 8, 0]);
        dib.extend_from_slice(&[0; 4]);
        dib.extend_from_slice(&[1 << (8 - bits), 0, 0, 0]);
    } else {
        dib.extend_from_slice(&[8, 10, 16, 0, 0, 0, 0, 0]);
        dib.extend_from_slice(&[4, 6, 8, 0, 0, 0, 0, 0]);
    }
    dib.extend_from_slice(&[0, 0, 0, 0, 0x40, 0, 0, 0]);
    dib
}

fn from_icon(bytes: &[u8]) -> Option<[u8; 4]> {
    let table = Arc::new(Table::default().page(PAGE, "text/html", LINK).reply(
        ICON,
        200,
        &[("content-type", "image/x-icon")],
        bytes,
    ));
    let mut app = app_over(table.clone());
    typed(&mut app, "example.org");
    pictured(&mut app);
    slots_free(&app);
    let icon = app.tab_icon(0)?;
    assert_eq!(icon.pixel(15, 0), Some([0; 4]));
    assert_eq!(icon.pixel(0, 15), Some([8, 10, 16, 255]));
    icon.pixel(0, 0)
}

#[test]
fn bitmap_icons_use_bottom_up_rows_mask_padding_and_alpha() {
    for bits in [1, 4, 8, 24, 32] {
        let dib = bitmap(bits);
        assert_eq!(
            from_icon(&ico(&[(2, u16::from(bits), &dib)])),
            Some([4, 6, 8, 255])
        );
    }
    // An all-zero alpha plane uses the mask. Nonzero alpha stands alone.
    let mut alpha = bitmap(32);
    alpha[43] = 255;
    alpha[51] = 128;
    alpha.truncate(56);
    assert_eq!(from_icon(&ico(&[(2, 32, &alpha)])), Some([2, 3, 4, 128]));
}

#[test]
fn an_older_writers_nonzero_reserved_entry_byte_does_not_hide_the_icon() {
    let mut bytes = ico(&[(2, 32, &bitmap(32))]);
    // Fourth byte of the first directory entry, after the six-byte header.
    bytes[6 + 3] = 0xff;
    assert_eq!(from_icon(&bytes), Some([4, 6, 8, 255]));
    bytes[0] = 0xff;
    assert!(from_icon(&bytes).is_none());
}

#[test]
fn malformed_icon_headers_dimensions_palette_and_masks_are_refused() {
    let mut bad_start = ico(&[(2, 32, &bitmap(32))]);
    bad_start[18..22].copy_from_slice(&u32::MAX.to_le_bytes());
    let mut invalid_color = bitmap(8);
    invalid_color[52] = 2;
    let mut compressed = bitmap(24);
    compressed[16] = 1;
    for icon in [
        vec![0, 0, 1, 0, 255, 255],
        bad_start,
        ico(&[(16, 32, &png(32, 32, [1, 2, 3]))]),
        ico(&[(16, 32, &bitmap(32))]),
        ico(&[(2, 32, &bitmap(32)[..63])]),
        ico(&[(2, 24, &compressed)]),
        ico(&[(2, 8, &invalid_color)]),
    ] {
        assert!(from_icon(&icon).is_none());
    }
}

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
