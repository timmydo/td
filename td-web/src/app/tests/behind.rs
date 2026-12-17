use super::*;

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
