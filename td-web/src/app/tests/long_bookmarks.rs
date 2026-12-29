use super::*;

#[test]
fn long_bookmark_removal_does_not_need_a_copy_of_the_address() {
    let dir = td_fs::TempDir::new("td-web-bookmark-remove").unwrap();
    let url = format!("https://example.org/{}", "x".repeat(6000));
    let mut app = app_with_profile(Arc::new(site().page(&url, "text/html", "Page")), &dir);
    app.open(&url);
    settle(&mut app);
    for via_menu in [false, true] {
        key(&mut app, "C-d");
        assert!(bookmarks::find(app.profile.as_ref().unwrap(), &url).is_some());
        if via_menu {
            key(&mut app, "F10");
            key(&mut app, "Down");
        }
        with_window_admission(&mut app, 0, |a| {
            key(a, if via_menu { "Return" } else { "C-d" })
        });
        assert_eq!(app.status_text(), "the bookmark is let go");
        assert!(bookmarks::find(app.profile.as_ref().unwrap(), &url).is_none());
    }
}

#[test]
fn long_bookmark_folder_only_needs_room_for_the_current_folder() {
    let dir = td_fs::TempDir::new("td-web-bookmark-folder").unwrap();
    let url = format!("https://example.org/{}", "x".repeat(6000));
    let mut app = app_with_profile(Arc::new(site().page(&url, "text/html", "Page")), &dir);
    app.open(&url);
    settle(&mut app);
    key(&mut app, "C-S-d");
    app.folders.set_text("Short").unwrap();
    key(&mut app, "Return");
    with_window_admission(&mut app, 1, |a| key(a, "C-S-d"));
    assert_eq!(app.focus, Focus::Folder);
    assert_eq!(app.folders.text(), "Short");
}

#[test]
fn long_bookmark_commands_distinguish_filing_on_a_blank_tab() {
    let dir = td_fs::TempDir::new("td-web-bookmark-blank").unwrap();
    let mut app = app_with_profile(Arc::new(site()), &dir);
    key(&mut app, "C-d");
    assert_eq!(app.status_text(), "no page to keep");
    key(&mut app, "C-S-d");
    assert_eq!(app.status_text(), "no page to file");
}

#[test]
fn long_bookmark_commands_use_the_complete_visible_address() {
    let dir = td_fs::TempDir::new("td-web-bookmarks").unwrap();
    let url = format!("https://example.org/?signature={}", "x".repeat(6000));
    let table = site().page(&url, "text/html", "<title>Signed</title>");
    let mut app = app_with_profile(Arc::new(table), &dir);
    app.open(&format!("{url}#top"));
    settle(&mut app);
    key(&mut app, "C-d");
    assert!(
        app.status_text().starts_with("bookmarked"),
        "{}",
        app.status_text()
    );
    key(&mut app, "C-S-d");
    assert_eq!(app.focus, Focus::Folder);
    let _ = app.folders.set_text("Long");
    key(&mut app, "Return");
    assert_eq!(app.status_text(), "the bookmark is in Long");
    let profile = app.profile.as_ref().ok().unwrap();
    let id = bookmarks::find(profile, &url).unwrap();
    assert_eq!(
        bookmarks::folder_of(profile, id, &app.window_budget)
            .unwrap()
            .as_str(),
        "Long"
    );
    key(&mut app, "F10");
    key(&mut app, "Down");
    key(&mut app, "Return");
    assert_eq!(app.status_text(), "the bookmark is let go");
}

#[test]
fn long_bookmark_menu_rechecks_the_original_row_before_removing_it() {
    let dir = td_fs::TempDir::new("td-web-menu-bookmarks").unwrap();
    let url = format!("https://example.org/{}", "x".repeat(6000));
    let mut app = app_with_profile(Arc::new(site().page(&url, "text/html", "<p>Page")), &dir);
    app.open(&url);
    settle(&mut app);
    let profile = app.profile.as_ref().ok().unwrap().try_clone().unwrap();
    let (store, table) = profile.of(&crate::profile::BOOKMARKS);
    let mut writing = store.writing();
    let row = format!("\0\0\0{url}");
    writing.put(table, &1u64.to_be_bytes(), row.as_bytes());
    writing.commit().unwrap();
    key(&mut app, "F10");
    assert_eq!(bookmarks::remove(&profile, 1), Forgetting::Done);
    key(&mut app, "Down");
    key(&mut app, "Return");
    assert_eq!(app.status_text(), "bookmarks changed, open the menu again");
    assert!(bookmarks::find(&profile, &url).is_none());
    with_window_admission(&mut app, 0, |a| key(a, "C-d"));
    assert!(app.status_text().contains("memory"));
    assert!(bookmarks::find(&profile, &url).is_none());
}
