use super::*;

fn page() -> App {
    let mut app = app(site().page(
        "https://example.org/search",
        "text/html",
        "<p>alpha beta alpha</p>",
    ));
    typed(&mut app, "example.org/search");
    key(&mut app, "C-f");
    app.input(Input::Paste("alpha"), &mut Board::default());
    app
}

#[test]
fn find_row_shows_results_and_keeps_shortcuts_in_step() {
    let mut app = page();
    let frame = framed_text(&mut app);
    for label in ["1/2", "Previous", "Next", "Close"] {
        assert!(frame.contains(label), "{frame}");
    }
    for (chord, at) in [
        ("C-g", 1),
        ("F3", 0),
        ("C-S-g", 1),
        ("S-F3", 0),
        ("S-Return", 1),
        ("Return", 0),
    ] {
        key(&mut app, chord);
        assert_eq!(app.current.view.at, at, "{chord}");
        assert!(framed_text(&mut app).contains(&format!("{}/2", at + 1)));
    }
    key(&mut app, "Escape");
    key(&mut app, "F3");
    assert_eq!(app.focus, Focus::Find);
    assert_eq!(app.current.view.at, 1);
    key(&mut app, "Escape");
    key(&mut app, "Escape");
    key(&mut app, "C-g");
    assert_eq!(app.current.view.at, 0);
    assert_eq!(app.selected_text().unwrap().unwrap(), "alpha");
}

#[test]
fn find_row_buttons_and_caret_are_local_to_the_visible_row() {
    let mut app = page();
    let y = app.status().rect().y + 12;
    let end = app.surface.width as i64;
    let next = (end - 90, y);
    let previous = (end - 150, y);
    let close = (end - 30, y);
    app.click_at(next, 100);
    assert_eq!(app.current.view.at, 1);
    app.drag_from(previous, next);
    assert_eq!(app.current.view.at, 1);
    app.click_at(previous, 200);
    assert_eq!(app.current.view.at, 0);
    app.message = Some(Cow::Borrowed("busy"));
    app.click_at(next, 300);
    assert_eq!(app.current.view.at, 0);
    app.click_at((8 + 2 * CELL_WIDTH as i64, y), 400);
    assert_eq!(app.query.caret(), 2);
    key(&mut app, "x");
    assert_eq!(app.query.text(), "alxpha");
    assert!(framed_text(&mut app).contains("No matches"));
    app.click_at(close, 500);
    assert_eq!(app.focus, Focus::Page);
}

#[test]
fn a_changed_window_query_replaces_the_parked_tabs_count() {
    let mut app = page();
    key(&mut app, "C-t");
    typed(&mut app, "example.org/search");
    key(&mut app, "C-f");
    app.input(Input::Paste("beta"), &mut Board::default());
    key(&mut app, "C-1");
    relaid(&mut app);
    key(&mut app, "C-f");
    assert_eq!(app.query.text(), "beta");
    assert_eq!(app.current.view.hits().len(), 1);
    assert_eq!(app.selected_text().unwrap().unwrap(), "beta");
}

#[test]
fn compact_find_and_entry_selection_follow_the_scale() {
    let mut app = page();
    let set_width = |app: &mut App, width| {
        app.surface = Surface::new(width, 600, Scale::new(2).unwrap()).unwrap();
        framed_text(app)
    };
    let frame = set_width(&mut app, 520);
    assert!(frame.contains("1/2"));
    assert!(!frame.contains("Previous"));
    app.click_at((520 - 84, 580), 100);
    assert_eq!(app.current.view.at, 1);
    app.drag_from((16, 580), (64, 580));
    assert_eq!(app.query.selected_text().unwrap(), Some("alp"));
    assert!(!set_width(&mut app, 480).contains("2/2"));
    app.click_at((480 - 140, 580), 200);
    assert_eq!(app.current.view.at, 0);
    set_width(&mut app, 180);
    app.click_at((150, 580), 300);
    assert_eq!(app.focus, Focus::Find);
    key(&mut app, "C-g");
    assert_eq!(app.current.view.at, 1);
    set_width(&mut app, 184);
    app.click_at((150, 580), 400);
    assert_eq!(app.focus, Focus::Page);
}

#[test]
fn find_retries_a_refusal_and_never_keeps_a_private_query() {
    let mut app = page();
    app.query.set_text("beta").unwrap();
    with_page_admission(&mut app, 0, App::refind);
    assert!(framed_text(&mut app).contains("Enter to try"));
    app.click_at((710, 590), 100);
    assert_eq!(app.selected_text().unwrap().unwrap(), "beta");
    key(&mut app, "C-S-p");
    assert!(app.private);
    key(&mut app, "F3");
    assert!(app.query.text().is_empty());
    app.input(Input::Paste("private"), &mut Board::default());
    key(&mut app, "C-S-p");
    key(&mut app, "C-f");
    assert!(app.query.text().is_empty());
}

#[test]
fn clearing_find_needs_no_budget_after_a_refusal() {
    let mut app = page();
    app.query.set_text("beta").unwrap();
    with_page_admission(&mut app, 0, |app| {
        app.refind();
        assert!(app.current.find_refused);
        key(app, "C-a");
        key(app, "Backspace");
        assert!(app.query.text().is_empty());
        assert!(!app.current.find_refused);
        assert!(app.current.view.hits.is_none());
        assert!(app.current.view.selection.is_none());
    });
}

#[test]
fn refused_remark_offers_retry_instead_of_the_old_count() {
    let mut app = page();
    let before = search_state(&app);
    with_page_admission(&mut app, 0, App::remark);
    assert_eq!(search_state(&app), before);
    assert!(framed_text(&mut app).contains("Enter to try"));
    key(&mut app, "Return");
    assert!(framed_text(&mut app).contains("1/2"));
}

#[test]
fn failed_refresh_after_close_allows_page_clicks() {
    let mut app = app(site());
    typed(&mut app, "example.org");
    key(&mut app, "C-f");
    app.input(Input::Paste("to"), &mut Board::default());
    key(&mut app, "Escape");
    with_page_admission(&mut app, 0, App::remark);
    assert!(app.current.find_refused);
    app.click_at(point(&app, 0, 0), 100);
    settle(&mut app);
    assert_eq!(app.address.text(), "https://example.org/a");
}

#[test]
fn menu_dismissal_does_not_click_through_to_find() {
    let mut app = page();
    let right = app.surface.width as i64;
    let next = (right - 90, app.status().rect().y + 12);
    app.click_at((right - 30, 12), 100);
    assert!(app.menu.is_some());
    app.click_at(next, 200);
    assert!(app.menu.is_none());
    assert_eq!(app.focus, Focus::Find);
    assert_eq!(app.current.view.at, 0);
    app.click_at(next, 300);
    assert_eq!(app.current.view.at, 1);
}

#[test]
fn opening_find_discards_a_previewed_address() {
    let dir = td_fs::TempDir::new("td-web-find-address").unwrap();
    let mut app = app_with_profile(Arc::new(cookie_sites()), &dir);
    typed(&mut app, "example.org/next");
    typed(&mut app, "example.org/");
    for chord in ["F3", "C-g", "C-f"] {
        key(&mut app, "C-l");
        app.paste("next");
        key(&mut app, "Down");
        assert_eq!(app.address.text(), "https://example.org/next");
        key(&mut app, chord);
        assert_eq!(app.focus, Focus::Find);
        assert!(app.suggestions.is_none());
        assert_eq!(app.address.text(), "https://example.org/");
        key(&mut app, "Escape");
    }
}

#[test]
fn a_find_drag_includes_the_release_position() {
    let mut app = page();
    let y = app.status().rect().y + 12;
    app.mouse(PointerPhase::Press, (8, y), false);
    app.mouse(PointerPhase::Move, (16, y), false);
    app.mouse(PointerPhase::Release, (32, y), false);
    assert_eq!(app.query.selected_text().unwrap(), Some("alp"));
}
