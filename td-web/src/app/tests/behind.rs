use super::*;

#[test]
fn background_redirect_includes_the_inherited_fragment_before_fetching() {
    let start = "https://example.org/start";
    for excess in [0, 1] {
        let target = format!(
            "{start}{}",
            "x".repeat(crate::address::MAX_URL - start.len() - 2 + excess)
        );
        let table = Arc::new(
            site()
                .redirect(start, &target)
                .page(&target, "text/html", "ok"),
        );
        let mut app = app_over(table.clone());
        app.open_tab(
            td_url::address(&format!("{start}#x")).unwrap(),
            false,
            crate::app::Chooser::Page,
        );
        app.poll_behind();
        idle(&app);
        assert_eq!(table.urls().len(), 2 - excess);
    }
}

#[test]
fn stopping_an_adopted_request_drops_late_response_cookies_and_redirects() {
    let home = "https://example.org/held";
    let table = site().reply(
        home,
        302,
        &[("set-cookie", "late=1"), ("location", "/b")],
        b"",
    );
    let (gate, release) = gate(table, &[home]);
    let mut app = app_over(gate.clone());
    app.open_tab(
        td_url::address(home).unwrap(),
        false,
        crate::app::Chooser::Page,
    );
    wait(&mut app, |_| out(&gate) == 1);
    key(&mut app, "C-Tab");
    assert!(app.loading.is_some());
    key(&mut app, "Escape");
    release.send(()).unwrap();
    idle(&app);
    assert_eq!(out(&gate), 1);
    let mut header = app.cookies.header_buffer().unwrap();
    app.cookies
        .header(&Url::parse(home).unwrap(), Context::SameSite, &mut header);
    assert!(header.as_str().is_empty());
}
