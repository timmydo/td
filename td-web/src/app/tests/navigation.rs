use super::*;
use crate::app::navigation::Hit;

#[test]
fn toolbar_paints_icons_at_each_scale_and_width() {
    for scale in [1, 2, 3, 4] {
        let mut a = app_at(Arc::new(cookie_sites()), scale);
        let s = i64::from(scale);
        for (width, centers, end) in [(320, [14, 42, 72], 88), (640, [16, 48, 80], 96)] {
            a.surface = Surface::new(
                width * s as usize,
                144 * s as usize,
                Scale::new(scale).unwrap(),
            )
            .unwrap();
            assert_eq!(a.address_rect().x, end * s);
            for (x, hit) in centers
                .into_iter()
                .zip([Hit::Back, Hit::Forward, Hit::Reload])
            {
                assert_eq!(a.navigation_hit(x * s, 12 * s), Some(hit));
                assert_ne!(a.navigation_hit(x * s, 24 * s), Some(hit));
            }
            let pixels = window_pixels(&mut a);
            let ink = td_ui::chrome::DISABLED.to_le_bytes();
            for x in centers {
                let at = if x == centers[2] {
                    (x * s, 6 * s)
                } else {
                    (x * s, 12 * s)
                };
                assert_eq!(pixel(&a, &pixels, at), ink);
            }
            assert!(!framed(&mut a)
                .iter()
                .any(|d| matches!(d.primitive, Primitive::Glyph { x, y, .. } if x < end * s && y < 24 * s)));
        }
    }
}

#[test]
fn toolbar_uses_history_and_requires_release_over_the_same_control() {
    let table = Arc::new(cookie_sites());
    let mut a = app_over(table.clone());
    typed(&mut a, "example.org/");
    typed(&mut a, "example.org/next");
    for (x, label) in [(16, "Back"), (48, "Forward"), (80, "Reload")] {
        a.motion(Some((x, 10)));
        assert!(a.status_text().starts_with(label));
    }
    a.motion(Some((16, 10)));
    let pixels = window_pixels(&mut a);
    assert_eq!(
        pixel(&a, &pixels, (16, 12)),
        (PAPER | 0xff000000).to_le_bytes()
    );
    assert_eq!(
        pixel(&a, &pixels, (16, 7)),
        (td_ui::raster::SELECTED | 0xff000000).to_le_bytes()
    );
    a.drag_from((20, 10), (48, 10));
    assert!(a.loading.is_none());
    a.click_at((20, 10), 100);
    settle(&mut a);
    assert_eq!(a.address.text(), "https://example.org/");
    a.click_at((48, 10), 200);
    settle(&mut a);
    assert_eq!(a.address.text(), "https://example.org/next");
    a.click_at((80, 10), 300);
    assert_eq!(a.navigation_hit(80, 10), Some(Hit::Stop));
    a.motion(Some((80, 10)));
    assert_eq!(a.status_text(), "Stop (Escape)");
    let pixels = window_pixels(&mut a);
    for point in [(76, 8), (83, 8), (80, 12), (76, 15), (83, 15)] {
        assert_eq!(
            pixel(&a, &pixels, point),
            (PAPER | 0xff000000).to_le_bytes()
        );
    }
    for point in [(80, 8), (76, 12), (83, 12), (80, 15)] {
        assert_eq!(
            pixel(&a, &pixels, point),
            (td_ui::raster::SELECTED | 0xff000000).to_le_bytes()
        );
    }
    settle(&mut a);
    assert_eq!(table.urls().len(), 5);
    assert_eq!(a.navigation_hit(80, 10), Some(Hit::Reload));
    assert_eq!(a.back.len(), 1);
}

#[test]
fn menu_mouse_selection_honours_privacy_and_keeps_history_out_of_the_tab_strip() {
    let dir = td_fs::TempDir::new("td-web-menu").unwrap();
    let table = Arc::new(cookie_sites());
    let mut a = app_with_profile(table.clone(), &dir);
    typed(&mut a, "example.org/");
    typed(&mut a, "example.org/next");
    typed(&mut a, "example.org/next");
    key(&mut a, "C-t");
    key(&mut a, "C-l");
    for c in ["e", "x", "a"] {
        key(&mut a, c);
    }
    assert_eq!(a.navigation_hit(250, 34), Some(Hit::Suggestion(0)));
    assert_eq!(a.navigation_hit(250, 58), Some(Hit::Suggestion(1)));
    let active = a.tabs.active();
    a.middle(250, 34);
    assert_eq!(a.tabs.len(), 2);
    a.drag_from((250, 34), (250, 58));
    assert_eq!(a.tabs.active(), active);
    assert!(a.loading.is_none());
    a.click_at((250, 58), 300);
    settle(&mut a);
    assert_eq!(a.address.text(), "https://example.org/");
    assert_eq!(a.tabs.active(), active);
    assert!(a.suggestions.is_none());
    key(&mut a, "C-l");
    for c in ["e", "x", "a"] {
        key(&mut a, c);
    }
    assert!(a.suggestions.is_some());
    let surface = a.surface;
    for label in [5, "https://example.or".len(), "https://example.org/".len()] {
        let width = (label + 5) * CELL_WIDTH;
        let total = if width < 176 { width } else { width + 88 };
        a.surface = Surface::new(total, 400, Scale::new(1).unwrap()).unwrap();
        assert_eq!(a.navigation_hit(a.address_rect().x + 5, 34), None);
    }
    a.surface = surface;
    assert!(a.status_text().starts_with("Down:"));
    a.show_address();
    assert!(a.suggestions.is_none());
    assert!(!a.status_text().starts_with("Down:"));
    key(&mut a, "C-l");
    for c in ["e", "x", "a"] {
        key(&mut a, c);
    }
    a.paste("m");
    assert!(a.suggestions.is_some());
    key(&mut a, "p");
    assert!(a.suggestions.is_some());
    key(&mut a, "C-S-Backspace");
    assert!(a.suggestions.is_none());
    key(&mut a, "C-S-p");
    key(&mut a, "C-l");
    for c in ["e", "x", "a"] {
        key(&mut a, c);
    }
    assert!(a.navigation_hit(250, 34).is_none());
}

#[test]
fn starting_completion_cancels_a_held_page_link_and_hides_a_clipped_host() {
    let dir = td_fs::TempDir::new("td-web-held-link").unwrap();
    let mut a = app_with_profile(Arc::new(site()), &dir);
    typed(&mut a, "example.org/");
    let link = point(&a, 0, 1);
    a.mouse(PointerPhase::Press, link, false);
    key(&mut a, "C-l");
    for c in ["e", "x", "a"] {
        key(&mut a, c);
    }
    assert_eq!(a.suggestions.as_ref().unwrap().len(), 1);
    a.mouse(PointerPhase::Release, link, false);
    assert!(a.loading.is_none());
    let width = ("https://example.or".len() + 5) * CELL_WIDTH;
    let total = if width < 176 { width } else { width + 88 };
    a.surface = Surface::new(total, 400, Scale::new(1).unwrap()).unwrap();
    assert_eq!(a.navigation_hit(a.address_rect().x + 5, 34), None);
}

#[test]
fn narrow_and_scaled_windows_keep_room_for_editing() {
    let mut a = app(cookie_sites());
    a.surface = Surface::new(500, 47, Scale::new(1).unwrap()).unwrap();
    assert_eq!(a.navigation_hit(80, 10), None);
    for (width, scale, left) in [(150, 1, 0), (350, 1, 88), (700, 2, 176), (900, 2, 192)] {
        a.surface = Surface::new(width, 400, Scale::new(scale).unwrap()).unwrap();
        let address = a.address_rect();
        assert_eq!(address.x, left);
        assert_eq!(address.width as i64 + left, width as i64);
        assert_eq!(a.navigation_hit(left, 10), None);
        if left > 0 {
            assert_eq!(a.navigation_hit(left - 1, 10), Some(Hit::Reload));
        }
    }
}

#[test]
fn toolbar_opens_and_reopens_tabs_with_mouse_and_keyboard() {
    let mut a = app(cookie_sites());
    let x = a.surface.width as i64;
    a.click_at((x - 80, 10), 100);
    assert_eq!(a.tabs.len(), 2);
    assert_eq!(a.focus, Focus::Address);
    key(&mut a, "C-w");
    assert_eq!(a.tabs.len(), 1);
    a.click_at((x - 24, 10), 200);
    key(&mut a, "Down");
    key(&mut a, "Return");
    assert_eq!(a.tabs.len(), 2);
    key(&mut a, "F10");
    key(&mut a, "Return");
    assert_eq!(a.tabs.len(), 3);
}

#[test]
fn menu_captures_input_over_links_and_never_replays_it() {
    let table = Arc::new(site());
    let mut a = app_over(table.clone());
    typed(&mut a, "example.org/");
    let link = point(&a, 0, 1);
    key(&mut a, "F10");
    assert!(a.menu.is_some());
    a.click_at(link, 100);
    assert!(a.menu.is_none());
    assert!(a.loading.is_none());
    key(&mut a, "F10");
    a.middle(link.0, link.1);
    assert!(a.menu.is_none());
    assert_eq!(a.tabs.len(), 1);
    key(&mut a, "F10");
    key(&mut a, "Escape");
    assert!(a.menu.is_none());
    key(&mut a, "F10");
    a.input(Input::Focus(false), &mut Board::default());
    assert!(a.menu.is_none());
    assert_eq!(table.urls().len(), 1);
}

#[test]
fn menu_controls_scale_with_the_address_and_support_bookmarks() {
    let dir = td_fs::TempDir::new("td-web-toolbar").unwrap();
    let mut a = app_with_profile(Arc::new(cookie_sites()), &dir);
    typed(&mut a, "example.org/");
    let scaled = Surface::new(1200, 800, Scale::new(2).unwrap()).unwrap();
    a.input(Input::Resize(scaled), &mut Board::default());
    relaid(&mut a);
    let rect = a.address_rect();
    assert_eq!(rect.x + i64::from(rect.width), 1008);
    assert_eq!(a.navigation_hit(1008, 12), Some(Hit::NewTab));
    assert_eq!(a.navigation_hit(1072, 12), Some(Hit::Menu));
    for expected in ["bookmarked", "the bookmark is let go"] {
        a.click_at((1130, 12), 100);
        a.click_at((1130, 3 * ROW as i64 * 2 + 12), 200);
        assert!(a.menu.is_none());
        assert!(a.status_text().starts_with(expected), "{}", a.status_text());
    }
    a.click_at((1130, 12), 300);
    a.click_at((1130, 6 * ROW as i64 * 2 + 12), 400);
    assert_eq!(a.focus, Focus::Find);
}

#[test]
fn unavailable_menu_keeps_the_editor_usable() {
    let mut a = app(cookie_sites());
    with_window_admission(&mut a, 0, |a| key(a, "F10"));
    assert!(a.menu.is_none());
    assert_eq!(a.status_text(), "no memory for the menu");
    a.surface = surface(132);
    key(&mut a, "F10");
    assert!(a.menu.is_none());
    key(&mut a, "C-l");
    key(&mut a, "a");
    assert_eq!(a.address.text(), "a");
}

#[test]
fn menu_key_repeats_cannot_escape_into_the_address_field() {
    let dir = td_fs::TempDir::new("td-web-menu-keys").unwrap();
    let mut a = app_with_profile(Arc::new(cookie_sites()), &dir);
    typed(&mut a, "example.org/");
    key(&mut a, "C-l");
    for c in "example.org/next".chars() {
        key(&mut a, &c.to_string());
    }
    key(&mut a, "F10");
    key(&mut a, "Down");
    key(&mut a, "Return");
    assert!(
        a.status_text().starts_with("bookmarked"),
        "{}",
        a.status_text()
    );
    a.input(
        Input::Key {
            chord: "Return",
            repeat: true,
        },
        &mut Board::default(),
    );
    assert!(a.loading.is_none());
    key(&mut a, "Return");
    settle(&mut a);
    assert_eq!(a.address.text(), "https://example.org/next");
    key(&mut a, "F10");
    key(&mut a, " ");
    assert_eq!(a.tabs.len(), 2);
    key(&mut a, "F10");
    a.go_by("https://example.org/", crate::app::Chooser::Elsewhere);
    assert!(a.menu.is_none());
}

#[test]
fn opening_a_menu_before_keyboard_focus_does_not_hide_later_suggestions() {
    let dir = td_fs::TempDir::new("td-menu-focus").unwrap();
    let mut a = app_with_profile(Arc::new(cookie_sites()), &dir);
    typed(&mut a, "example.org/");
    let mut board = Board::default();
    a.input(Input::Focus(false), &mut board);
    a.click_at((776, 12), 20);
    a.input(Input::Focus(true), &mut board);
    assert!(a.menu.is_some());
    key(&mut a, "Escape");
    key(&mut a, "C-l");
    key(&mut a, "e");
    key(&mut a, "x");
    assert!(a.suggestions.is_some());
}

#[test]
fn parked_links_fetch_before_selection_and_consume_the_answer_once() {
    let table = Arc::new(site());
    let mut app = app_over(table.clone());
    typed(&mut app, "example.org/");
    let next = "https://example.org/b";
    let from = table.urls().len();
    app.open_tab(
        td_url::address(next).unwrap(),
        false,
        crate::app::Chooser::Page,
    );
    app.poll(0);
    idle(&app);
    app.poll(0);
    assert_eq!(asked_since(&table, from), [next]);
    assert_eq!(app.address.text(), "https://example.org/");
    key(&mut app, "C-Tab");
    settle(&mut app);
    assert_eq!(app.address.text(), next);
    assert_eq!(asked_since(&table, from), [next]);
}

#[test]
fn two_background_gets_overlap_without_crowding_out_the_foreground() {
    let urls = [
        "https://example.org/bg1",
        "https://example.org/bg2",
        "https://example.org/bg3",
    ];
    let (gate, release) = gate(site(), &urls);
    let mut app = app_over(gate.clone());
    for url in urls {
        app.open_tab(
            td_url::address(url).unwrap(),
            false,
            crate::app::Chooser::Page,
        );
    }
    wait(&mut app, |_| out(&gate) >= 2);
    assert!(app.background_busy());
    assert_eq!(
        app.tabs.iter().flatten().filter(|t| t.arriving()).count(),
        2
    );
    typed(&mut app, "example.org/b");
    assert_eq!(out(&gate), 3);
    assert_eq!(app.address.text(), "https://example.org/b");
    assert!(app.evict_kept(usize::MAX));
    assert!(!app.background_busy());
    drop(release);
    idle(&app);
    app.poll(0);
    assert_eq!(out(&gate), 3);
}

#[test]
fn history_reuses_only_explicitly_public_fresh_anonymous_gets() {
    let url = "https://example.org/cache";
    for (control, cookie, hits) in [
        ("public, max-age=120", false, 1),
        ("max-age=120", false, 2),
        ("public, max-age=0", false, 2),
        ("public, no-store, max-age=120", false, 2),
        ("public, max-age=120", true, 2),
    ] {
        let table = Arc::new(site().reply(
            url,
            200,
            &[("content-type", "text/html"), ("cache-control", control)],
            b"<p>Cached page",
        ));
        let mut app = app_over(table.clone());
        typed(&mut app, url);
        typed(&mut app, "example.org/b");
        if cookie {
            app.cookies.keep(
                &Url::parse(url).unwrap(),
                &[("set-cookie".into(), "x=y".into())],
            );
        }
        app.step(Motion::Back);
        settle(&mut app);
        assert_eq!(page_text(&app).trim(), "Cached page");
        let requests = || table.urls().iter().filter(|u| *u == url).count();
        assert_eq!(requests(), hits, "{control}");
        app.reload();
        settle(&mut app);
        assert_eq!(requests(), hits + 1);
    }
}

#[test]
fn history_discards_cached_bodies_on_pressure_or_session_change() {
    let url = "https://example.org/cache";
    let redirect = "https://example.org/redirect";
    for cause in ["pressure", "write", "redirect"] {
        let table = Arc::new(
            site()
                .reply(
                    url,
                    200,
                    &[
                        ("content-type", "text/html"),
                        ("cache-control", "public, max-age=120"),
                    ],
                    b"<p>New version",
                )
                .reply(redirect, 302, &[("location", url)], b""),
        );
        let mut app = app_over(table.clone());
        typed(&mut app, url);
        if cause == "redirect" {
            typed(&mut app, redirect);
        }
        typed(&mut app, "example.org/b");
        if cause == "pressure" {
            idle(&app);
            drained(&app.renderer);
            let hold = app.page_cache.as_ref().unwrap().try_clone().unwrap();
            let before = app.renderer.budget().used();
            app.evict_kept(usize::MAX);
            assert!(app.renderer.budget().used() < before);
            drop(hold);
        } else if cause == "write" {
            app.cookies.invalidate_documents();
        }
        let before = table.urls().len();
        app.step(Motion::Back);
        settle(&mut app);
        assert_eq!(asked_since(&table, before), [url], "{cause}");
    }
}
