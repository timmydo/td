use super::*;

#[test]
fn address_search_is_explicit_for_single_words_and_encodes_one_parameter() {
    let table = Arc::new(Table::default());
    let mut a = app_over(table.clone());
    key(&mut a, "C-k");
    a.input(Input::Paste("a+b&ü#"), &mut Board::default());
    assert!(table.urls().is_empty());
    key(&mut a, "Return");
    settle(&mut a);
    typed(&mut a, "rust language");
    typed(&mut a, "intranet");
    typed(&mut a, "example.org/a path");
    assert_eq!(
        table.urls(),
        [
            "https://duckduckgo.com/?q=a%2Bb%26%C3%BC%23",
            "https://duckduckgo.com/?q=rust+language",
            "https://intranet/",
            "https://example.org/a%20path",
        ]
    );
}

#[test]
fn bookmark_suggestions_survive_clearing_history_and_merge_duplicates() {
    let dir = td_fs::TempDir::new("td-web-search").unwrap();
    let mut a = app_with_profile(Arc::new(site()), &dir);
    typed(&mut a, "example.org/");
    key(&mut a, "C-d");
    key(&mut a, "C-l");
    a.paste("example");
    assert_eq!(a.suggestions.as_ref().unwrap().len(), 1);
    key(&mut a, "Escape");
    key(&mut a, "C-S-Backspace");
    key(&mut a, "C-l");
    a.paste("example");
    assert!(a.suggestions.is_some());
    key(&mut a, "Down");
    key(&mut a, "C-d");
    assert!(a.suggestions.is_none());
    assert_eq!(a.address.text(), "example");
    key(&mut a, "C-d");
    key(&mut a, "C-S-p");
    key(&mut a, "C-l");
    a.paste("example");
    assert!(a.suggestions.is_none());
}

#[test]
fn new_tab_shows_local_shortcuts() {
    let mut a = app(Table::default());
    let frame = framed_text(&mut a);
    assert!(frame.contains("DuckDuckGo"), "{frame}");
}

#[test]
fn provider_is_kept_and_private_changes_are_discarded() {
    let dir = td_fs::TempDir::new("td-web-search-pref").unwrap();
    let table = Arc::new(Table::default());
    let mut a = app_with_profile(table.clone(), &dir);
    a.cycle_search();
    drop(a);
    let mut a = app_with_profile(table.clone(), &dir);
    assert_eq!(a.provider.label(), "Search: Google");
    key(&mut a, "C-S-p");
    a.cycle_search();
    assert_eq!(a.provider.label(), "Search: Bing");
    key(&mut a, "C-S-p");
    typed(&mut a, "?rust");
    assert_eq!(table.urls(), ["https://www.google.com/search?q=rust"]);
    a.cycle_search();
    a.cycle_search();
    typed(&mut a, "not submitted");
    assert_eq!(table.urls().len(), 1);
    assert!(a.status_text().contains("search is off"));
}

#[test]
fn a_long_address_search_keeps_the_whole_encoded_query() {
    let expected = format!("https://duckduckgo.com/?q={}", "%21".repeat(2000));
    let table = Arc::new(Table::default().page(&expected, "text/html", "<p>done</p>"));
    let mut a = app_over(table.clone());
    key(&mut a, "C-k");
    a.paste(&"!".repeat(2000));
    key(&mut a, "Return");
    settle(&mut a);
    assert_eq!(table.urls().len(), 1);
    assert_eq!(a.address.text(), expected);
}

#[test]
fn searches_never_fall_back_or_truncate() {
    let table = Arc::new(Table::default());
    let mut a = app_over(table.clone());
    a.open("not a url");
    settle(&mut a);
    typed(&mut a, "https://bad host.example/");
    key(&mut a, "C-k");
    a.paste(&"!".repeat(23000));
    key(&mut a, "Return");
    assert!(a.status_text().contains("69026"));
    assert!(table.urls().is_empty());
}

#[test]
fn a_new_title_still_ranks_as_a_bookmark() {
    let dir = td_fs::TempDir::new("td-web-search-title").unwrap();
    let a = app_with_profile(Arc::new(site()), &dir);
    let profile = a.profile.as_ref().unwrap();
    let url = Url::parse("https://example.org/").unwrap();
    bookmarks::add(profile, &a.window_budget, "Old name", &url.text()).unwrap();
    history::record(profile, &a.window_budget, &url, Some("New name"), 1);
    for index in 2..9 {
        history::record(
            profile,
            &a.window_budget,
            &Url::parse(&format!("https://example.org/{index}")).unwrap(),
            Some("New name"),
            index,
        );
    }
    let found = suggest::suggest(profile, "new", &a.window_budget).unwrap();
    assert_eq!(found.first().unwrap().url.as_str(), "https://example.org/");
}

#[test]
fn the_new_tab_opens_local_tools_without_fetching() {
    let dir = td_fs::TempDir::new("td-new-tab").unwrap();
    let table = Arc::new(Table::default());
    let mut app = app_with_profile(table.clone(), &dir);
    for label in [
        "Search history",
        "Manage bookmarks",
        "Search tabs",
        "Downloads",
        "Settings",
    ] {
        let rect = app
            .start_buttons()
            .find(|(_, _, name)| *name == label)
            .unwrap()
            .0
            .rect();
        app.click_at((rect.x + 4, rect.y + 4), 100);
        assert!(app.switcher.is_some() || app.menu.is_some(), "{label}");
        key(&mut app, "Escape");
        assert!(app.menu.is_none() && app.switcher.is_none());
    }
    assert!(table.urls().is_empty());
}
