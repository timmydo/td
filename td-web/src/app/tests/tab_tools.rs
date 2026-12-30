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
fn profile_long_addresses_can_be_found_by_the_tail_or_across_the_authority() {
    let url = format!("https://example.org/signed/{}?code=ABC", "x".repeat(6000));
    let mut a = app(site().page(&url, "text/html", "<title>Long</title>"));
    a.open(&url);
    settle(&mut a);
    key(&mut a, "C-t");
    typed(&mut a, "example.org/b");
    for query in ["code=abc", "ORG/SIGN"] {
        key(&mut a, "C-2");
        key(&mut a, "C-S-a");
        a.input(Input::Paste(query), &mut Board::default());
        key(&mut a, "Return");
        assert_eq!(a.tabs.active(), 0, "{query}");
    }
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

fn visit_at(app: &App, url: &str, title: &str, when: u64) {
    assert!(history::record(
        app.profile.as_ref().unwrap(),
        &app.window_budget,
        &Url::parse(url).unwrap(),
        Some(title),
        when
    ));
}

#[test]
fn history_picker_pages_and_finds_a_match_beyond_the_first_batch() {
    let dir = td_fs::TempDir::new("td-history-picker-pages").unwrap();
    let mut app = app_with_profile(Arc::new(site()), &dir);
    let newest = history::BATCH * 2 + 7;
    for index in 0..=newest {
        visit_at(
            &app,
            &format!("https://example.org/{index}"),
            &format!("Visit {index}."),
            index as u64,
        );
    }
    key(&mut app, "C-M-h");
    let first = format!("Visit {newest}.");
    assert!(framed_text(&mut app).contains(&first));
    key(&mut app, "PageDown");
    assert!(framed_text(&mut app).contains(&format!("Visit {}.", newest - history::BATCH)));
    key(&mut app, "PageUp");
    assert!(framed_text(&mut app).contains(&first));
    app.input(Input::Paste("Visit 0."), &mut Board::default());
    assert!(app.history_picker_pending());
    app.poll(0);
    assert!(app.history_picker_pending());
    app.poll(0);
    assert!(!app.history_picker_pending());
    assert!(framed_text(&mut app).contains("Visit 0."));
    key(&mut app, "C-a");
    app.input(Input::Paste("missing"), &mut Board::default());
    assert!(app.history_picker_pending());
    key(&mut app, "C-a");
    app.input(Input::Paste(&first), &mut Board::default());
    assert!(!app.history_picker_pending());
    assert!(framed_text(&mut app).contains(&first));
    key(&mut app, "Escape");
    assert!(app.switcher.is_none());
}

#[test]
fn history_picker_requires_confirmation_and_only_removes_the_chosen_scope() {
    let dir = td_fs::TempDir::new("td-history-picker-remove").unwrap();
    let mut app = app_with_profile(Arc::new(site()), &dir);
    let now = cookies::now();
    visit_at(&app, "https://example.org/a", "First", now);
    visit_at(&app, "https://example.org/b", "Second", now - 1);
    visit_at(&app, "http://example.org:8080/a", "Third", now - 2);
    visit_at(&app, "https://cdn.example.org/a", "Fourth", now - 3);
    visit_at(&app, "https://elsewhere.org/a", "Fifth", now - 7200);
    key(&mut app, "C-h");
    relaid(&mut app);
    assert!(page_text(&app).contains("First"));
    key(&mut app, "C-M-h");
    key(&mut app, "C-Delete");
    assert!(framed_text(&mut app).contains("Forget page"));
    app.input(
        Input::Key {
            chord: "C-Delete",
            repeat: true,
        },
        &mut Board::default(),
    );
    assert_eq!(history_rows(&app).len(), 5);
    key(&mut app, "Escape");
    assert_eq!(history_rows(&app).len(), 5);
    for (tabs, scope, remaining) in [(0, "page", 4), (1, "host", 2), (2, "last hour", 1)] {
        key(&mut app, "C-M-h");
        key(&mut app, "C-Delete");
        for _ in 0..tabs {
            key(&mut app, "Tab");
        }
        assert!(framed_text(&mut app).contains(&format!("Forget {scope}")));
        key(&mut app, "C-Delete");
        assert!(app.switcher.is_none());
        let rows = history_rows(&app);
        assert_eq!(rows.len(), remaining, "{rows:?}");
        assert!(rows.iter().all(|s| !s.contains("First")));
        relaid(&mut app);
        assert!(!page_text(&app).contains("First"));
        assert!(page_text(&app).contains("Fifth"));
        assert_eq!(rows.iter().any(|s| s.contains("Fourth")), remaining > 1);
        assert!(rows.iter().any(|s| s.contains("Fifth")));
    }
}

#[test]
fn history_picker_cancels_removal_on_change() {
    let dir = td_fs::TempDir::new("td-history-picker-stale").unwrap();
    let mut app = app_with_profile(Arc::new(site()), &dir);
    visit_at(&app, "https://example.org/a", "Before", 30);
    key(&mut app, "C-M-h");
    key(&mut app, "C-Delete");
    visit_at(&app, "https://example.org/a", "After", 40);
    key(&mut app, "C-Delete");
    assert!(app.switcher.is_none());
    assert!(history_rows(&app).iter().any(|s| s.contains("After")));
}

#[test]
fn library_search_filters_by_url_title_and_folder_without_navigating_to_edit() {
    let dir = td_fs::TempDir::new("td-library").unwrap();
    let mut app = app_with_profile(Arc::new(site()), &dir);
    typed(&mut app, "example.org/");
    key(&mut app, "C-d");
    typed(&mut app, "example.org/b");
    key(&mut app, "C-M-b");
    assert!(app.switcher.is_some());
    app.input(Input::Paste("HoME"), &mut Board::default());
    key(&mut app, "C-S-d");
    assert_eq!(app.focus, Focus::Folder);
    key(&mut app, "x");
    key(&mut app, "Return");
    assert_eq!(app.title(), "B - td-web");
    key(&mut app, "C-M-b");
    assert!(framed_text(&mut app).contains("[x] Home"));
    key(&mut app, "C-Delete");
    assert!(framed_text(&mut app).contains("again"));
    key(&mut app, "Escape");
    let bookmarked = |a: &App| bookmarks::find(a.profile.as_ref().unwrap(), "https://example.org/");
    assert!(bookmarked(&app).is_some());
    key(&mut app, "C-M-b");
    key(&mut app, "x");
    key(&mut app, "C-Delete");
    key(&mut app, "C-Delete");
    assert!(bookmarked(&app).is_none());
    key(&mut app, "C-M-h");
    assert!(app.switcher.is_some());
    app.input(Input::Paste("home"), &mut Board::default());
    key(&mut app, "Return");
    settle(&mut app);
    assert_eq!(app.title(), "Home - td-web");
    key(&mut app, "C-M-h");
    app.input(Input::Paste("ORG/B"), &mut Board::default());
    key(&mut app, "Return");
    settle(&mut app);
    assert_eq!(app.title(), "B - td-web");
    key(&mut app, "C-S-p");
    key(&mut app, "C-M-h");
    assert!(app.switcher.is_none());
}

#[test]
fn confirming_removal_shows_the_whole_address_and_cancels_the_folder_edit() {
    let dir = td_fs::TempDir::new("td-remove-bookmark").unwrap();
    let url = format!("https://example.org/{}last-part", "folder/".repeat(36));
    let table = site().page(&url, "text/html", "<title>Shared title</title><p>test");
    let mut app = app_with_profile(Arc::new(table), &dir);
    typed(&mut app, &url);
    key(&mut app, "C-S-d");
    assert!(app.filing.is_some());
    key(&mut app, "C-M-b");
    key(&mut app, "C-Delete");
    let status = |app: &mut App| {
        let rect = app.status().rect();
        framed(app)
            .iter()
            .filter_map(|d| match d.primitive {
                Primitive::Glyph { x, y, scalar, .. } if rect.contains(x, y) => Some(scalar),
                _ => None,
            })
            .collect::<String>()
    };
    let start = status(&mut app);
    assert!(
        start.contains("example.org/") && !start.contains("last-part"),
        "{start}"
    );
    key(&mut app, "End");
    let end = status(&mut app);
    assert!(end.contains("last-part"), "{end}");
    key(&mut app, "C-Delete");
    assert!(app.filing.is_none());
    assert_ne!(app.focus, Focus::Folder);
    assert!(bookmarks::find(app.profile.as_ref().unwrap(), &url).is_none());
}

#[test]
fn removing_another_bookmark_dismisses_a_covered_folder_editor() {
    let dir = td_fs::TempDir::new("td-folder-dismiss").unwrap();
    let mut app = app_with_profile(Arc::new(site()), &dir);
    typed(&mut app, "example.org/");
    key(&mut app, "C-d");
    typed(&mut app, "example.org/b");
    key(&mut app, "C-S-d");
    key(&mut app, "x");
    assert!(app.filing.is_some());
    key(&mut app, "C-M-b");
    app.input(Input::Paste("Home"), &mut Board::default());
    key(&mut app, "C-Delete");
    key(&mut app, "C-Delete");
    let profile = app.profile.as_ref().unwrap();
    assert!(bookmarks::find(profile, "https://example.org/").is_none());
    assert!(bookmarks::find(profile, "https://example.org/b").is_some());
    assert!(app.filing.is_none());
    assert_ne!(app.focus, Focus::Folder);
}

/// The list opens and finds in every bookmark the table can hold, and in
/// one past what the profile's own file held.
#[test]
fn library_search_holds_as_many_bookmarks_as_are_kept() {
    let dir = td_fs::TempDir::new("td-library-full").unwrap();
    let mut app = app_with_profile(Arc::new(site()), &dir);
    let most = crate::profile::OWN_BOOKMARKS.rows;
    let mut from = 0;
    for count in [crate::profile::BOOKMARKS.rows + 1, most] {
        let profile = app.profile.as_ref().unwrap();
        let added = bookmarks::add_all(profile, &app.window_budget, |put| {
            for n in from..count {
                put(
                    "",
                    &format!("Kept {n}."),
                    &format!("https://example.org/{n}"),
                );
            }
        });
        assert_eq!(added.unwrap().added, count - from);
        from = count;
        key(&mut app, "C-M-b");
        assert!(app.switcher.is_some(), "{count}: {:?}", app.message);
        let sought = format!("Kept {}.", count - 1);
        app.input(Input::Paste(&sought), &mut Board::default());
        assert!(framed_text(&mut app).contains(&sought));
        key(&mut app, "Escape");
    }
    // Past it, the person is told, and nothing is let go.
    typed(&mut app, "example.org/");
    key(&mut app, "C-d");
    let said = app.message.clone().unwrap();
    assert!(said.contains("20000"), "{said}");
}
