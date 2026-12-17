use super::*;

#[test]
fn zoom_reflows_the_page_and_keeps_the_toolbar_and_link_target() {
    let mut app = app(site());
    typed(&mut app, "example.org/");
    let toolbar = app.address_rect();
    let width = app.want().width;
    key(&mut app, "C-+");
    relaid(&mut app);
    assert!(app.want().width < width);
    assert_eq!(laid(&app).want, app.want());
    assert_eq!(app.address_rect(), toolbar);
    app.click_at(point(&app, 0, 1), 500);
    settle(&mut app);
    assert_eq!(app.address.text(), "https://example.org/a");
    assert!(app.want().width < width);
    key(&mut app, "C-0");
    relaid(&mut app);
    assert_eq!(app.want().width, width);
}

#[test]
fn a_zoom_override_survives_restart_but_never_crosses_a_private_boundary() {
    let dir = td_fs::TempDir::new("td-web-zoom").unwrap();
    let table = Arc::new(cookie_sites());
    {
        let mut app = app_with_profile(table.clone(), &dir);
        typed(&mut app, "example.org/");
        key(&mut app, "C-=");
        relaid(&mut app);
        assert_eq!(laid(&app).want.zoom.percent(), 110);
        typed(&mut app, "other.example/");
        assert_eq!(laid(&app).want.zoom.percent(), 100);
        typed(&mut app, "other.example/go");
        relaid(&mut app);
        assert_eq!(laid(&app).want.zoom.percent(), 110);
        key(&mut app, "C-S-p");
        typed(&mut app, "example.org/");
        assert_eq!(laid(&app).want.zoom.percent(), 100);
        key(&mut app, "C--");
        relaid(&mut app);
        assert_eq!(laid(&app).want.zoom.percent(), 90);
        key(&mut app, "C-S-p");
        typed(&mut app, "example.org/");
        assert_eq!(laid(&app).want.zoom.percent(), 110);
        idle(&app);
    }
    let mut app = app_with_profile(table, &dir);
    typed(&mut app, "example.org/next");
    assert_eq!(laid(&app).want.zoom.percent(), 110);
    key(&mut app, "C-0");
    relaid(&mut app);
    assert_eq!(laid(&app).want.zoom.percent(), 100);
    app.profile.as_ref().unwrap().each(&profile::ZOOM, |_, _| {
        panic!("reset did not clear override")
    });
}

#[test]
fn control_wheel_and_menu_zoom_are_bounded_and_independent_of_screen_scale() {
    let mut app = app(site());
    let surface = Surface::new(1600, 1200, Scale::new(2).unwrap()).unwrap();
    app.input(Input::Resize(surface), &mut Board::default());
    typed(&mut app, "example.org/");
    let mut board = Board::default();
    app.control_wheel(-3, 0, &mut board);
    relaid(&mut app);
    assert_eq!(app.pane().density(), 2.2);
    assert_eq!(laid(&app).want.environment().resolution_dppx, 2.2);
    app.control_wheel(3, 0, &mut board);
    relaid(&mut app);
    assert_eq!(app.pane().density(), 2.0);
    key(&mut app, "F10");
    app.click_at((1420, 11 * ROW as i64 * 2 + 12), 400);
    relaid(&mut app);
    assert_eq!(app.pane().density(), 2.2);
    for _ in 0..12 {
        key(&mut app, "C--");
    }
    relaid(&mut app);
    assert_eq!(app.pane().density(), 1.0);
    for _ in 0..18 {
        key(&mut app, "C-+");
    }
    relaid(&mut app);
    assert_eq!(app.pane().density(), 4.0);
    assert_eq!(app.surface, surface);
}

#[test]
fn zoom_matches_media_queries_and_paints_text_at_the_measured_size() {
    let markup = "<style>p{font-size:20px}#extra{display:none}\
        @media (min-resolution:1.05dppx){#extra{display:block}}</style>\
        <p>Q</p><p id=extra>large</p>";
    let mut app = app(Table::default().page("https://example.org/", "text/html", markup));
    typed(&mut app, "example.org/");
    let size = |a: &mut App| {
        framed(a).iter().find_map(|draw| match draw.primitive {
            Primitive::Glyph {
                scalar: 'Q', style, ..
            } => style.size.fixed(),
            _ => None,
        })
    };
    assert_eq!(size(&mut app), Some(20));
    assert!(!framed_text(&mut app).contains("large"));
    key(&mut app, "C-+");
    relaid(&mut app);
    assert_eq!(size(&mut app), Some(22));
    assert!(framed_text(&mut app).contains("large"));
}

#[test]
fn zoom_reset_remains_available_after_a_resource_failure() {
    let mut app = app(site());
    typed(&mut app, "example.org/");
    key(&mut app, "C-+");
    relaid(&mut app);
    assert_eq!(app.zoom_level().percent(), 110);
    let old = std::mem::replace(&mut app.current.doc.body, Body::Resources);
    if let Body::Page(page) = old {
        app.renderer.let_go(Dropped::Page(page));
    }
    key(&mut app, "C-0");
    assert_eq!(app.zoom_level().percent(), 100);
    key(&mut app, "C-r");
    settle(&mut app);
    assert_eq!(laid(&app).want.zoom.percent(), 100);
}

#[test]
fn exact_density_is_shared_by_media_and_geometry() {
    let mut app = app(site());
    let surface = Surface::new(1800, 1200, Scale::new(3).unwrap()).unwrap();
    app.input(Input::Resize(surface), &mut Board::default());
    typed(&mut app, "example.org/");
    key(&mut app, "C-+");
    relaid(&mut app);
    assert_eq!(laid(&app).want.environment().resolution_dppx, 3.3);
    assert_eq!(app.pane().density(), 3.3);
    assert_eq!(app.current.view.frame(&app.pane()).density(), 3.3);
}

#[test]
fn a_script_replacing_a_zooming_page_clamps_to_the_new_layout() {
    let mut app = app(Table::default().page(
        "https://example.org/",
        "text/html",
        "<div style='height:3000px'>before</div><script>document.addEventListener('click',()=>{document.title='updated'})</script>",
    ));
    app.script = true;
    typed(&mut app, "example.org/");
    let pane = app.pane();
    let old = app.current.laid().unwrap().try_clone().unwrap();
    app.current.view.end(&old, &pane);
    let old_y = app.current.view.y;
    key(&mut app, "C--");
    app.click_at((pane.rect.x + 40, pane.rect.y + 120), 500);
    drained(&app.renderer);
    app.poll(0);
    assert_eq!(app.current.doc.title.as_deref(), Some("updated"));
    assert_eq!(laid(&app).want.zoom.percent(), 90);
    let after = app.current.view.y;
    let pane = app.pane();
    let end = app.current.laid().unwrap().try_clone().unwrap();
    app.current.view.end(&end, &pane);
    assert!(app.current.view.y < old_y);
    assert!(
        after <= app.current.view.y,
        "{after} > {}",
        app.current.view.y
    );
}

#[test]
fn wheel_zoom_cannot_release_a_menu_repeat() {
    let mut a = app(site());
    typed(&mut a, "example.org/");
    key(&mut a, "F10");
    key(&mut a, "C-w");
    a.click_at((25, 10), 100);
    assert!(a.menu.is_none());
    a.control_wheel(-1, 0, &mut Board::default());
    a.input(
        Input::Key {
            chord: "C-w",
            repeat: true,
        },
        &mut Board::default(),
    );
    assert!(!a.quit);
    relaid(&mut a);
    assert_eq!(a.zoom_level().percent(), 110);
}

#[test]
fn zoom_survives_private_mode_even_without_a_profile() {
    let mut a = app(site());
    typed(&mut a, "example.org/");
    key(&mut a, "C-+");
    relaid(&mut a);
    key(&mut a, "C-S-p");
    typed(&mut a, "example.org/");
    assert_eq!(a.zoom_level().percent(), 100);
    key(&mut a, "C-S-p");
    typed(&mut a, "example.org/");
    assert_eq!(a.zoom_level().percent(), 110);
}

#[test]
fn navigation_keeps_its_initial_zoom_through_script_startup() {
    let mut a = app(site());
    typed(&mut a, "example.org/");
    key(&mut a, "C-r");
    assert!(a.loading.is_some());
    key(&mut a, "C-+");
    settle(&mut a);
    assert_eq!(a.zoom_level().percent(), 100);
}
