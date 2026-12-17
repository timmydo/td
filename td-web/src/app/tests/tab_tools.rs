use super::*;

fn three() -> App {
    let mut app = app(site());
    typed(&mut app, "example.org/");
    key(&mut app, "C-t");
    typed(&mut app, "example.org/a");
    key(&mut app, "C-t");
    typed(&mut app, "example.org/b");
    app
}

#[test]
fn pin_and_reopen_keep_the_tab_at_the_front() {
    let mut app = three();
    key(&mut app, "C-M-p");
    assert_eq!(app.tabs.active(), 0);
    assert!(framed_text(&mut app).contains("*B"));
    key(&mut app, "C-w");
    key(&mut app, "C-S-t");
    settle(&mut app);
    assert_eq!(app.tabs.active(), 0);
    assert!(framed_text(&mut app).contains("*B"));
    key(&mut app, "C-M-p");
    assert!(!framed_text(&mut app).contains("*B"));
}

#[test]
fn dragging_over_another_tab_moves_the_source() {
    let mut app = three();
    let strip = app.strip().unwrap();
    let first = strip.tab(0).unwrap();
    let third = strip.tab(2).unwrap();
    app.drag_from((first.x + 5, first.y + 5), (third.x + 5, third.y + 5));
    settle(&mut app);
    assert_eq!(app.tabs.active(), 2);
    assert_eq!(app.title(), "Home - td-web");
    key(&mut app, "C-1");
    assert_eq!(app.title(), "A - td-web");
}

#[test]
fn searching_finds_a_tab_by_title_and_url() {
    let mut app = three();
    key(&mut app, "C-S-a");
    for c in ["h", "o", "m"] {
        key(&mut app, c);
    }
    key(&mut app, "Return");
    assert_eq!(app.tabs.active(), 0);
    key(&mut app, "C-S-a");
    app.input(Input::Paste("ORG/A"), &mut Board::default());
    key(&mut app, "Return");
    assert_eq!(app.tabs.active(), 1);
}

#[test]
fn duplicate_keeps_the_fragment_and_starts_with_fresh_history() {
    let mut app = app(site());
    typed(&mut app, "example.org/");
    typed(&mut app, "example.org/a#top");
    key(&mut app, "C-M-d");
    settle(&mut app);
    assert_eq!(app.tabs.len(), 2);
    assert_eq!(app.address.text(), "https://example.org/a#top");
    assert!(app.back.is_empty());
    key(&mut app, "C-1");
    assert_eq!(app.back.len(), 1);
}

#[test]
fn selecting_and_dismissing_search_use_window_controls_only() {
    let mut app = three();
    let y = app.status().rect().y;
    key(&mut app, "C-S-a");
    assert!(framed_text(&mut app).contains("Search tabs"));
    app.click_at((20, y - 2 * ROW as i64 + 6), 100);
    assert_eq!(app.tabs.active(), 1);
    key(&mut app, "C-S-a");
    app.input(Input::Paste("unmatched"), &mut Board::default());
    assert!(framed_text(&mut app).contains("No matching tabs"));
    key(&mut app, "Return");
    assert!(app.switcher.is_some());
    app.click_at((20, 10), 200);
    assert!(app.switcher.is_none());
    assert_eq!(app.tabs.active(), 1);
    key(&mut app, "C-S-a");
    app.input(Input::Focus(false), &mut Board::default());
    assert!(app.switcher.is_none());
}

#[test]
fn a_pin_boundary_cannot_be_dragged_across() {
    let mut app = three();
    key(&mut app, "C-M-p");
    let strip = app.strip().unwrap();
    let first = strip.tab(0).unwrap();
    let third = strip.tab(2).unwrap();
    app.drag_from((first.x + 5, first.y + 5), (third.x + 5, third.y + 5));
    assert_eq!(app.tabs.active(), 0);
    assert!(app.tabs.pinned(0));
    key(&mut app, "C-S-p");
    assert!(!app.tabs.pinned(0));
    assert_eq!(app.tabs.len(), 1);
}

#[test]
fn switcher_refusal_keeps_the_address_usable() {
    let mut app = app(site());
    key(&mut app, "C-l");
    with_window_admission(&mut app, 0, |a| key(a, "C-S-a"));
    assert!(app.switcher.is_none());
    key(&mut app, "a");
    assert_eq!(app.address.text(), "a");
}

#[test]
fn a_delayed_tab_search_paste_cannot_replace_an_address() {
    let mut app = three();
    key(&mut app, "C-l");
    key(&mut app, "C-S-a");
    key(&mut app, "C-v");
    key(&mut app, "Escape");
    app.input(Input::Paste("late"), &mut Board::default());
    assert_eq!(app.address.text(), "https://example.org/b");
}

#[test]
fn changing_the_live_title_does_not_move_the_selected_match() {
    let mut app = three();
    key(&mut app, "C-1");
    app.title = "B first - td-web".to_string();
    key(&mut app, "C-S-a");
    key(&mut app, "b");
    key(&mut app, "Down");
    app.title = "Different - td-web".to_string();
    key(&mut app, "Return");
    assert_eq!(app.tabs.active(), 2);
}

#[test]
fn a_page_change_cannot_take_over_search_input() {
    let mut app = three();
    key(&mut app, "C-S-a");
    app.open("https://example.org/c");
    settle(&mut app);
    key(&mut app, "h");
    assert!(app.switcher.is_some());
    key(&mut app, "Return");
    assert_eq!(app.tabs.active(), 0);
}

#[test]
fn reopening_search_does_not_inherit_a_pending_paste() {
    let mut app = three();
    for c in ["C-S-a", "C-v", "Escape", "C-S-a"] {
        key(&mut app, c);
    }
    app.input(Input::Paste("old"), &mut Board::default());
    assert!(framed_text(&mut app).contains("Search tabs"));
    key(&mut app, "C-v");
    app.input(Input::Paste("home"), &mut Board::default());
    key(&mut app, "Return");
    assert_eq!(app.tabs.active(), 0);
}
