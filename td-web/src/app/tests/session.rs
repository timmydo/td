use super::*;

#[test]
fn restore_is_opt_in_and_keeps_pin_order_and_active_page() {
    let dir = td_fs::TempDir::new("td-web-resume").unwrap();
    {
        let mut app = app_with_profile(Arc::new(site()), &dir);
        assert!(!app.restores_tabs());
        typed(&mut app, "example.org/b");
        app.save_tabs().unwrap();
    }
    {
        let mut app = app_with_profile(Arc::new(site()), &dir);
        app.resume_tabs(false);
        assert!(app.loading.is_none());
        assert!(!app.restores_tabs());
        key(&mut app, "F10");
        for _ in 0..32 {
            if framed_text(&mut app).contains("Restore on launch") {
                break;
            }
            key(&mut app, "Down");
        }
        key(&mut app, "Return");
        assert!(app.restores_tabs());
        typed(&mut app, "example.org/");
        key(&mut app, "C-t");
        typed(&mut app, "example.org/a#place");
        key(&mut app, "C-M-p");
        key(&mut app, "C-t");
        typed(&mut app, "example.org/b");
        key(&mut app, "C-2");
        assert_eq!(app.title(), "Home - td-web");
        app.save_tabs().unwrap();
    }
    {
        let table = Arc::new(site());
        let mut app = app_with_profile(table.clone(), &dir);
        app.resume_tabs(false);
        settle(&mut app);
        assert_eq!(app.tabs.len(), 3);
        assert_eq!(app.tabs.active(), 1);
        assert!(app.tabs.pinned(0));
        assert_eq!(table.urls(), ["https://example.org/"]);
        key(&mut app, "C-1");
        settle(&mut app);
        assert_eq!(app.address.text(), "https://example.org/a#place");
        assert!(app.back.is_empty());
    }
}

#[test]
fn a_long_address_leaves_short_tabs_and_visits_restorable() {
    let dir = td_fs::TempDir::new("td-web-long-restore").unwrap();
    let long = format!("https://example.org/{}", "x".repeat(6000));
    let short = "https://example.org/a";
    {
        let index = Arc::new(site().page(&long, "text/html", "<p>long</p>"));
        let mut app = app_with_profile(index, &dir);
        app.toggle_restore();
        app.open(short);
        settle(&mut app);
        key(&mut app, "C-t");
        app.open(&long);
        settle(&mut app);
        assert_eq!(page_text(&app).trim(), "long");
        app.save_tabs().unwrap();
    }
    let mut app = app_with_profile(Arc::new(site()), &dir);
    app.resume_tabs(false);
    key(&mut app, "C-1");
    settle(&mut app);
    assert_eq!(app.address.text(), short);
    assert!(history_rows(&app)
        .iter()
        .any(|visit| visit.starts_with(short)));
}

#[test]
fn profile_long_addresses_survive_a_restart_without_wrapping_at_16_bits() {
    let dir = td_fs::TempDir::new("td-web-profile-address").unwrap();
    let prefix = "https://example.org/";
    let long = format!(
        "{prefix}{}",
        "x".repeat(crate::address::MAX_URL - prefix.len())
    );
    let site = Arc::new(site().page(&long, "text/html", "<p>at limit</p>"));
    {
        let mut app = app_with_profile(site.clone(), &dir);
        app.toggle_restore();
        for at in ["https://example.org/a", &long, "https://example.org/b"] {
            if app.current.doc.url.is_some() {
                key(&mut app, "C-t");
            }
            app.open(at);
            settle(&mut app);
        }
        app.save_tabs().unwrap();
    }
    let mut app = app_with_profile(site, &dir);
    app.resume_tabs(false);
    settle(&mut app);
    assert_eq!(app.tabs.len(), 3);
    let parked = app.tabs.get(1).flatten().unwrap();
    assert!(parked.here.as_ref().unwrap().retained.charged());
    assert_eq!(app.address.text(), "https://example.org/b");
    key(&mut app, "C-2");
    settle(&mut app);
    assert_eq!(app.address.text().len(), crate::address::MAX_URL);
    assert_eq!(app.address.text(), long);
    assert!(history_rows(&app).iter().any(|row| row.starts_with(&long)));
}

#[test]
fn profile_long_addresses_name_the_omission_without_naming_the_visit() {
    let dir = td_fs::TempDir::new("td-web-profile-visit").unwrap();
    let long = format!("https://example.org/private-token?{}", "x".repeat(60_000));
    let table = Arc::new(site().page(&long, "text/html", "ok"));
    let app = app_with_profile(table.clone(), &dir);
    {
        let profile = app.profile.as_ref().unwrap();
        let mut write = profile.of(&crate::profile::HISTORY).0.writing();
        let ordinary = td_url::MAX_URL + 12 + 13 + "history".len();
        let rows = (crate::profile::OWN_HISTORY.bytes - 32_000) / ordinary;
        for n in 0..rows {
            let prefix = format!("https://example.org/kept/{n}?");
            let name = format!("{prefix}{}", "x".repeat(td_url::MAX_URL - prefix.len()));
            write.put(&crate::profile::HISTORY, name.as_bytes(), &[0; 12]);
        }
        // Reclaiming this long row alone would still leave too little room.
        let previous = format!("https://example.org/old?{}", "y".repeat(6000));
        write.put(&crate::profile::HISTORY, previous.as_bytes(), &[0; 12]);
        write.commit().unwrap();
    }
    drop(app);
    let mut app = app_with_profile(table, &dir);
    let before = history_rows(&app);
    app.open(&long);
    settle(&mut app);
    assert!(
        app.status_text().contains("not saved in history"),
        "{}",
        app.status_text()
    );
    assert!(!app.status_text().contains("private-token"));
    assert_eq!(history_rows(&app), before);
}

#[test]
fn profile_long_addresses_omit_only_the_excess_tabs_and_say_so() {
    let dir = td_fs::TempDir::new("td-web-profile-full").unwrap();
    let mut app = app_with_profile(Arc::new(site()), &dir);
    app.clock.fixed = Some(0);
    app.toggle_restore();
    typed(&mut app, "example.org/a");
    for n in 0..32 {
        let prefix = format!("https://example.org/{n}#");
        let long = format!(
            "{prefix}{}",
            "x".repeat(crate::address::MAX_URL - prefix.len())
        );
        let (reference, _room) = crate::address::address(&app.window_budget, &long)
            .unwrap()
            .into_charged();
        app.open_tab(reference, false, crate::app::Chooser::Person);
    }
    app.open_tab(
        td_url::address("example.org/b").unwrap(),
        false,
        crate::app::Chooser::Person,
    );
    assert_eq!(app.tabs.len(), 34);
    app.message = None;
    app.checkpoint(50_000);
    let kept = app
        .profile
        .as_ref()
        .unwrap()
        .scan(&crate::profile::SESSION, |rows| {
            rows.filter(|(key, _)| *key != b"on")
                .map(|(_, value)| value.len())
                .collect::<Vec<_>>()
        });
    assert_eq!(kept.len(), 33);
    assert_eq!(
        kept.iter()
            .filter(|&&size| size == crate::address::MAX_URL)
            .count(),
        31
    );
    assert!(
        app.status_text().contains("not saved"),
        "{}",
        app.status_text()
    );
    let file = || std::fs::read(dir.path().join("td-web/profile.tdkv")).unwrap();
    let before = file();
    app.checkpoint(60_000);
    assert_eq!(file(), before);
    drop(app);
    let mut app = app_with_profile(Arc::new(site()), &dir);
    app.resume_tabs(false);
    settle(&mut app);
    assert_eq!(app.address.text(), "https://example.org/a");
    let parked = app.tabs.get(1).flatten().unwrap();
    assert!(parked.here.as_ref().unwrap().retained.charged());
    key(&mut app, "C-S-Tab");
    settle(&mut app);
    assert_eq!(app.address.text(), "https://example.org/b");
}

#[test]
fn profile_long_addresses_failed_checkpoint_keeps_the_old_snapshot() {
    let dir = td_fs::TempDir::new("td-web-session-memory").unwrap();
    let url = format!("https://example.org/{}", "a".repeat(6000));
    let mut app = app_with_profile(Arc::new(site().page(&url, "text/html", "long")), &dir);
    app.clock.fixed = Some(0);
    app.toggle_restore();
    typed(&mut app, "example.org/a");
    app.save_tabs().unwrap();
    app.open(&url);
    settle(&mut app);
    let file = || std::fs::read(dir.path().join("td-web/profile.tdkv")).unwrap();
    let before = file();
    with_window_admission(&mut app, 1, |a| a.checkpoint(50_000));
    assert!(app.checkpoint_failed);
    assert_eq!(file(), before);
    app.checkpoint(60_000);
    assert!(!app.checkpoint_failed);
    drop(app);
    let mut app = app_with_profile(Arc::new(site()), &dir);
    app.resume_tabs(false);
    assert!(app.loading.as_ref().is_some_and(|l| l.url.text() == url));
}

#[test]
fn a_launch_address_gets_a_fresh_tab_without_fetching_the_saved_page() {
    let dir = td_fs::TempDir::new("td-web-resume-arg").unwrap();
    {
        let mut app = app_with_profile(Arc::new(site()), &dir);
        app.toggle_restore();
        typed(&mut app, "example.org/a");
        app.save_tabs().unwrap();
    }
    let table = Arc::new(site());
    let mut app = app_with_profile(table.clone(), &dir);
    app.resume_tabs(true);
    app.open("https://example.org/b");
    settle(&mut app);
    assert_eq!(app.tabs.len(), 2);
    assert_eq!(app.tabs.active(), 1);
    assert_eq!(table.urls(), ["https://example.org/b"]);
    key(&mut app, "C-1");
    settle(&mut app);
    assert_eq!(app.address.text(), "https://example.org/a");
}

#[test]
fn restoration_preserves_a_cross_site_links_cookie_context() {
    let dir = td_fs::TempDir::new("td-web-resume-link").unwrap();
    {
        let mut app = app_with_profile(Arc::new(site()), &dir);
        app.toggle_restore();
        typed(&mut app, "example.org/");
        let link = td_url::address("https://other.example/a").unwrap();
        app.open_tab(link, false, crate::app::Chooser::Page);
        app.save_tabs().unwrap();
    }
    let mut app = app_with_profile(Arc::new(site()), &dir);
    app.resume_tabs(false);
    settle(&mut app);
    let link = app
        .tabs
        .iter()
        .flatten()
        .next()
        .unwrap()
        .here
        .as_ref()
        .unwrap();
    assert!(matches!(link.context, Context::CrossSiteNavigation));
}

#[test]
fn private_tabs_are_never_saved_and_forgetting_clears_the_snapshot() {
    let dir = td_fs::TempDir::new("td-web-resume-private").unwrap();
    {
        let mut app = app_with_profile(Arc::new(site()), &dir);
        app.toggle_restore();
        typed(&mut app, "example.org/a");
        app.save_tabs().unwrap();
        key(&mut app, "C-S-p");
        typed(&mut app, "example.org/b");
        assert!(!app.restores_tabs());
        app.toggle_restore();
        app.save_tabs().unwrap();
    }
    {
        let mut app = app_with_profile(Arc::new(site()), &dir);
        app.resume_tabs(false);
        settle(&mut app);
        assert_eq!(app.address.text(), "https://example.org/a");
        key(&mut app, "C-S-Backspace");
        assert!(!app.restores_tabs());
        app.save_tabs().unwrap();
    }
    let mut app = app_with_profile(Arc::new(site()), &dir);
    app.resume_tabs(false);
    assert!(app.loading.is_none());
    assert!(!app.restores_tabs());
}

#[test]
fn a_bad_saved_row_or_an_allocation_refusal_restores_nothing() {
    let dir = td_fs::TempDir::new("td-web-resume-damaged").unwrap();
    {
        let mut app = app_with_profile(Arc::new(site()), &dir);
        app.toggle_restore();
        typed(&mut app, "example.org/a");
        app.save_tabs().unwrap();
    }
    let mut app = app_with_profile(Arc::new(site()), &dir);
    with_window_admission(&mut app, 0, |a| a.resume_tabs(false));
    assert!(app.loading.is_none());
    assert_eq!(app.tabs.len(), 1);
    {
        let mut write = app.profile.as_ref().unwrap().writing();
        write.put(&profile::SESSION, &[1, 0], b"file:///bad");
        write.commit().unwrap();
    }
    app.resume_tabs(false);
    assert!(app.loading.is_none());
    assert_eq!(app.tabs.len(), 1);
    app.toggle_restore();
    assert!(!app.restores_tabs());
}

#[test]
fn saving_rejects_post_answers() {
    let dir = td_fs::TempDir::new("td-web-resume-post").unwrap();
    let table = Arc::new(latin_page());
    {
        let mut app = app_with_profile(table, &dir);
        app.toggle_restore();
        typed(&mut app, "example.org/f");
        let button = on_control(&app, by_id(&app, "go"));
        app.click_at(button, 100);
        settle(&mut app);
        assert!(app.current.posted.is_some());
        app.save_tabs().unwrap();
    }
    let mut app = app_with_profile(Arc::new(site()), &dir);
    app.resume_tabs(false);
    assert!(app.loading.is_none());
    assert!(app.current.visible_url().is_none());
}

#[test]
fn a_completed_external_visit_stays_cross_site_on_launch() {
    let dir = td_fs::TempDir::new("td-web-resume-cross").unwrap();
    {
        let mut app = app_with_profile(Arc::new(site()), &dir);
        app.toggle_restore();
        app.go_by("https://example.org/a", crate::app::Chooser::Elsewhere);
        settle(&mut app);
        app.save_tabs().unwrap();
    }
    let mut app = app_with_profile(Arc::new(site()), &dir);
    app.resume_tabs(true);
    let page = app.tabs.iter().flatten().next().unwrap();
    assert_eq!(
        page.here.as_ref().unwrap().context,
        Context::CrossSiteNavigation
    );
}

#[test]
fn a_restoring_or_stopped_page_survives_an_early_exit() {
    let dir = td_fs::TempDir::new("td-web-resume-stop").unwrap();
    {
        let mut app = app_with_profile(Arc::new(site()), &dir);
        app.toggle_restore();
        typed(&mut app, "example.org/b");
        app.save_tabs().unwrap();
    }
    for stop in [false, true] {
        let mut app = app_with_profile(Arc::new(site()), &dir);
        app.resume_tabs(false);
        assert!(app.loading.is_some());
        if stop {
            app.stop();
        }
        app.save_tabs().unwrap();
        settle(&mut app);
        idle(&app);
    }
    let mut app = app_with_profile(Arc::new(site()), &dir);
    app.resume_tabs(false);
    settle(&mut app);
    assert_eq!(app.address.text(), "https://example.org/b");
}

#[test]
fn a_failed_post_never_becomes_a_get_on_restart() {
    let dir = td_fs::TempDir::new("td-web-resume-post-error").unwrap();
    {
        let table = site().page(
            "https://example.org/form",
            "text/html",
            "<form action=/missing method=post><input type=submit id=go></form>",
        );
        let mut app = app_with_profile(Arc::new(table), &dir);
        app.toggle_restore();
        typed(&mut app, "example.org/form");
        let button = on_control(&app, by_id(&app, "go"));
        app.click_at(button, 100);
        settle(&mut app);
        assert_eq!(app.address.text(), "https://example.org/missing");
        let notice = page_text(&app);
        assert!(notice.contains("already have reached") && !notice.contains("F5"));
        key(&mut app, "C-t");
        app.save_tabs().unwrap();
    }
    let mut app = app_with_profile(Arc::new(site()), &dir);
    app.resume_tabs(false);
    assert_eq!(app.tabs.len(), 1);
    assert!(app.loading.is_none());
}

#[test]
fn a_saved_redirect_keeps_public_reach_and_withholds_strict_cookies() {
    let dir = td_fs::TempDir::new("td-web-resume-redirect").unwrap();
    {
        let mut app = app_with_profile(Arc::new(cookie_sites()), &dir);
        app.toggle_restore();
        typed(&mut app, "other.example/go");
        assert_eq!(app.address.text(), "https://example.org/next");
        app.save_tabs().unwrap();
    }
    let table = Arc::new(cookie_sites());
    let mut app = app_with_profile(table.clone(), &dir);
    let url = Url::parse("https://example.org/").unwrap();
    app.cookies.keep(
        &url,
        &[
            ("set-cookie".into(), "strict=1; SameSite=Strict".into()),
            ("set-cookie".into(), "lax=1".into()),
        ],
    );
    app.resume_tabs(false);
    settle(&mut app);
    assert_eq!(
        table.sent(),
        [("https://example.org/next".into(), "lax=1".into())]
    );
    assert_eq!(table.reach(), [("https://example.org/next".into(), true)]);
}

#[test]
fn an_offline_launch_keeps_the_address_and_request_restrictions() {
    let dir = td_fs::TempDir::new("td-web-resume-offline").unwrap();
    {
        let mut app = app_with_profile(Arc::new(cookie_sites()), &dir);
        app.toggle_restore();
        typed(&mut app, "other.example/go");
        app.save_tabs().unwrap();
    }
    {
        let mut app = app_with_profile(Arc::new(Table::default()), &dir);
        app.resume_tabs(false);
        settle(&mut app);
        assert_eq!(app.address.text(), "https://example.org/next");
        app.save_tabs().unwrap();
    }
    let table = Arc::new(cookie_sites());
    let mut app = app_with_profile(table.clone(), &dir);
    app.resume_tabs(false);
    assert_eq!(
        app.loading.as_ref().unwrap().request.context,
        Context::CrossSiteNavigation
    );
    settle(&mut app);
    assert_eq!(table.reach(), [("https://example.org/next".into(), true)]);
}

#[test]
fn invalid_launch_addresses_never_displace_a_saved_tab() {
    let dir = td_fs::TempDir::new("td-web-full-session").unwrap();
    {
        let mut a = app_with_profile(Arc::new(site()), &dir);
        a.toggle_restore();
        typed(&mut a, "example.org/");
        for _ in 1..=MAX_TABS {
            a.open_tab(
                td_url::address("example.org/a").unwrap(),
                false,
                crate::app::Chooser::Person,
            );
        }
        assert_eq!(a.tabs.len(), MAX_TABS);
        assert_eq!(a.status_text(), crate::app::TABS_FULL);
        a.save_tabs().unwrap();
    }
    for address in ["not an address", "mailto:a@example.org"] {
        let mut a = app_with_profile(Arc::new(site()), &dir);
        a.launch(Some(address));
        settle(&mut a);
        assert_eq!(a.tabs.len(), MAX_TABS);
        assert_eq!(a.tabs.active(), 0);
        assert_eq!(a.address.text(), "https://example.org/");
        a.save_tabs().unwrap();
    }
}

/// A list an older td-web holds is written as it reads it, a longer one in
/// a form of its own; both come back in order, and one unchanged is not
/// written again.
#[test]
fn a_short_list_stays_in_the_older_form() {
    let dir = td_fs::TempDir::new("td-web-long-session").unwrap();
    let mut a = app_with_profile(Arc::new(site()), &dir);
    a.toggle_restore();
    typed(&mut a, "example.org/");
    let open = |a: &mut App, n: usize| {
        let url = td_url::address(&format!("example.org/a#{n}")).unwrap();
        a.open_tab(url, false, crate::app::Chooser::Person);
    };
    let keys = |a: &App| -> Vec<usize> {
        let profile = a.profile.as_ref().unwrap();
        profile.scan(&crate::profile::SESSION, |rows| {
            rows.filter(|(key, _)| *key != b"on")
                .map(|(key, _)| key.len())
                .collect()
        })
    };
    let file = || std::fs::read(dir.path().join("td-web/profile.tdkv")).unwrap();
    for n in 1..32 {
        open(&mut a, n);
    }
    a.save_tabs().unwrap();
    assert_eq!(keys(&a), [2; 32]);
    open(&mut a, 32);
    a.save_tabs().unwrap();
    assert_eq!(keys(&a), [3; 33]);
    let written = file();
    a.save_tabs().unwrap();
    assert_eq!(file(), written, "nothing changed");
    drop(a);
    let mut a = app_with_profile(Arc::new(site()), &dir);
    a.resume_tabs(false);
    assert_eq!((a.tabs.len(), a.tabs.active()), (33, 0));
    settle(&mut a);
    key(&mut a, "C-S-Tab");
    settle(&mut a);
    let last = a.address.text().to_owned();
    key(&mut a, "C-w");
    a.save_tabs().unwrap();
    assert_eq!(keys(&a), [2; 32], "short again, without {last}");
}

#[test]
fn enabling_restoration_keeps_the_menu_accessible_at_23_columns() {
    let dir = td_fs::TempDir::new("td-web-small-session").unwrap();
    let mut a = app_with_profile(Arc::new(site()), &dir);
    a.input(
        Input::Resize(Surface::new(23 * CELL_WIDTH, 600, Scale::new(1).unwrap()).unwrap()),
        &mut Board::default(),
    );
    for _ in 0..2 {
        key(&mut a, "F10");
        assert!(a.menu.is_some(), "{}", a.status_text());
        key(&mut a, "Escape");
        a.toggle_restore();
    }
}

#[test]
fn an_interrupted_session_recovers_the_last_checkpoint_only_if_enabled() {
    let dir = td_fs::TempDir::new("td-web-checkpoint").unwrap();
    {
        let mut app = app_with_profile(Arc::new(site()), &dir);
        typed(&mut app, "example.org/");
        app.clock.fixed = Some(6000);
        app.poll(0);
    }
    {
        let mut app = app_with_profile(Arc::new(site()), &dir);
        app.resume_tabs(false);
        assert!(app.loading.is_none());
        app.clock.fixed = Some(0);
        app.toggle_restore();
        app.poll(u64::MAX);
        typed(&mut app, "example.org/b");
        app.clock.fixed = Some(6000);
        app.poll(0);
        typed(&mut app, "example.org/");
        app.poll(u64::MAX);
        key(&mut app, "C-S-p");
        typed(&mut app, "example.org/secret");
        app.clock.fixed = Some(20000);
        app.poll(0);
    }
    let mut app = app_with_profile(Arc::new(site()), &dir);
    app.resume_tabs(false);
    settle(&mut app);
    assert_eq!(app.address.text(), "https://example.org/b");
}

#[test]
fn checkpoint_warnings_yield_to_user_actions_and_end_when_disabled() {
    let dir = td_fs::TempDir::new("td-web-retry").unwrap();
    let mut app = app_with_profile(Arc::new(site()), &dir);
    app.clock.fixed = Some(0);
    for forget in [false, true] {
        app.toggle_restore();
        app.message = None;
        app.checkpoint_failed = true;
        assert!(app.status_text().contains("retry"));
        typed(&mut app, "example.org/");
        app.hover = Some(0);
        assert!(!app.status_text().contains("retry"));
        app.hover = None;
        if forget {
            app.forget_history(td_alloc::Alloc::UNLIMITED);
        } else {
            app.toggle_restore();
        }
        assert!(!app.checkpoint_failed);
    }
}
