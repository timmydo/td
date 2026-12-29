use super::*;

#[test]
fn location_uses_the_final_address_and_the_judged_base() {
    let start = "https://initial.example/go";
    let final_url = "https://example.org/posts/new?q=1";
    let markup = r#"<base href="../links/"><p id=x>before</p>
        <script>
          if(document.URL===location.href && document.documentURI===String(location) &&
             location===document.location && location.href==="https://example.org/posts/new?q=1" &&
             location.hash==="" && document.referrer==="" &&
             document.baseURI==="https://example.org/links/") {
            document.getElementById('x').textContent='ok';
            document.addEventListener('click',()=>{
              if (Reflect.set(window,"location","/other"))
                Reflect.set(location,"href","next");
            });
          }
        </script>"#;
    let next = "https://example.org/links/next";
    let table = Arc::new(
        Table::default()
            .redirect(start, final_url)
            .page(final_url, "text/html", markup)
            .page(next, "text/html", "<p>next</p>"),
    );
    let mut app = app_over(table.clone());
    app.script = true;
    app.open("https://initial.example/go#private");
    settle(&mut app);
    relaid(&mut app);
    assert_eq!(page_text(&app).trim(), "ok");
    assert_eq!(table.urls(), [start, final_url]);
    app.click_at(point(&app, 0, 1), 5000);
    wait(&mut app, |app| {
        app.current.task.is_none() && app.loading.is_none()
    });
    assert_eq!(table.urls(), [start, final_url, next]);
    assert_eq!(app.address.text(), next);
    assert!(table.reach()[2].1);
}

fn address_point(app: &App, column: i64) -> (i64, i64) {
    let rect = app.address_rect();
    let cell = app.scale() * CELL_WIDTH as i64;
    let at = (
        rect.x + cell * (column + 1) + 1,
        rect.y + i64::from(rect.height) / 2,
    );
    assert!(rect.contains(at.0, at.1));
    at
}

#[test]
fn click_to_replace_then_place_or_extend_the_caret() {
    let mut app = app(site());
    typed(&mut app, "example.org/");
    let start = address_point(&app, 8);
    let end = address_point(&app, 15);
    app.click_at(start, 10);
    assert_eq!(app.focus, Focus::Address);
    assert_eq!(copied(&mut app), ["https://example.org/"]);
    app.click_at(start, 20);
    assert_eq!(app.address.selection(), None);
    assert_eq!(app.address.caret(), 8);
    app.shift_click(end);
    assert_eq!(app.address.selected_text().unwrap(), Some("example"));
    key(&mut app, "Escape");
    app.click_at(end, 30);
    key(&mut app, "a");
    assert_eq!(app.address.text(), "a");
}

#[test]
fn drag_from_the_page_selects_an_address_range_without_following_a_link() {
    let mut app = app(site());
    typed(&mut app, "example.org/");
    for scale in [1, 2] {
        app.surface = Surface::new(1600, 960, Scale::new(scale).unwrap()).unwrap();
        let start = address_point(&app, 8);
        let end = address_point(&app, 15);
        app.drag_from(end, start);
        assert_eq!(app.address.selected_text().unwrap(), Some("example"));
        app.mouse(PointerPhase::Press, start, false);
        app.mouse(PointerPhase::Release, (end.0, end.1 + 90), false);
        assert_eq!(app.address.selected_text().unwrap(), Some("example"));
        key(&mut app, "Escape");
    }
    app.surface = surface(800);
    let link = point(&app, 0, 1);
    app.drag_from(address_point(&app, 15), link);
    assert_eq!(app.address.selection(), Some((0, 15)));
    assert!(app.loading.is_none());
    assert!(app.current.view.selection.is_none());
}

#[test]
fn drag_past_the_edge_scrolls_by_character_without_repeating_on_release() {
    let mut app = app(site());
    app.surface = surface(150);
    let text = "https://example.org/ä/尾";
    app.input(Input::Paste(text), &mut Board::default());
    let rect = app.address_rect();
    let entry = TextEntry::new(app.surface, rect).unwrap();
    app.address.reveal(entry);
    let first = app.address.first();
    assert!(first > 1);
    let start = address_point(&app, entry.columns() as i64 - 1);
    let past = (rect.x - 2, start.1);
    app.mouse(PointerPhase::Press, start, false);
    app.mouse(PointerPhase::Move, past, false);
    assert_eq!(app.address.first(), first - 1);
    let lower = (past.0, past.1 + 1);
    app.mouse(PointerPhase::Move, lower, false);
    assert_eq!(app.address.first(), first - 2);
    app.mouse(PointerPhase::Release, lower, false);
    assert_eq!(app.address.first(), first - 2);
    let expected: String = text
        .chars()
        .skip(first - 2)
        .take(entry.columns() + 1)
        .collect();
    assert_eq!(
        app.address.selected_text().unwrap(),
        Some(expected.as_str())
    );
}

#[test]
fn cancel_or_new_input_ends_the_address_drag() {
    let mut app = app(site());
    typed(&mut app, "example.org/");
    let start = address_point(&app, 8);
    let end = address_point(&app, 15);
    for event in [
        Input::CancelPointer,
        Input::Focus(false),
        Input::Resize(surface(800)),
    ] {
        app.mouse(PointerPhase::Press, start, false);
        app.input(event, &mut Board::default());
        app.mouse(PointerPhase::Move, end, false);
        app.mouse(PointerPhase::Release, end, false);
        assert_eq!(app.address.selection(), None);
        assert_eq!(app.address.caret(), 8);
        key(&mut app, "Escape");
    }
    app.mouse(PointerPhase::Press, start, false);
    key(&mut app, "C-l");
    app.mouse(PointerPhase::Release, end, false);
    assert_eq!(app.address.selection(), Some((0, 20)));
    app.mouse(PointerPhase::Press, end, false);
    app.show_address();
    app.mouse(PointerPhase::Release, start, false);
    // Selected whole by the replacement, not to where the drag was let go.
    assert_eq!(app.address.selection(), Some((0, 20)));
}

#[test]
fn pasted_addresses_offer_local_history_only_until_focus_leaves() {
    let dir = td_fs::TempDir::new("td-web-paste").unwrap();
    let mut app = app_with_profile(Arc::new(site()), &dir);
    typed(&mut app, "example.org/");
    let mut board = Board::default();
    app.input(Input::Paste("exa\nignored"), &mut board);
    assert_eq!(app.address.text(), "exa");
    assert!(app.suggestions.is_some());
    app.input(Input::Focus(false), &mut board);
    assert!(app.suggestions.is_none());
    assert!(!app.status_text().starts_with("Down:"));
    app.input(Input::Paste("m"), &mut board);
    assert!(app.suggestions.is_none());
    app.input(Input::Focus(true), &mut board);
    key(&mut app, "Backspace");
    app.input(Input::Paste("m"), &mut board);
    assert!(app.suggestions.is_some());
    key(&mut app, "Down");
    assert_eq!(app.address.text(), "https://example.org/");
    key(&mut app, "Up");
    assert_eq!(app.address.text(), "exam");
    key(&mut app, "Escape");
    assert!(app.suggestions.is_none());
    key(&mut app, "C-S-p");
    app.input(Input::Paste("exa"), &mut board);
    assert!(app.suggestions.is_none());
}
