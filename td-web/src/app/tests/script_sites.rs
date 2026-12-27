//! A site switch changes future admissions and retires old documents.
use super::*;

const A: &str = "https://example.org/app";
const B: &str = "https://other.example/app";
const APP: &str = r#"<p id=x>off</p><noscript>!</noscript>
<script>document.getElementById('x').textContent='on'</script>"#;

fn visit(app: &mut App, url: &str, want: &str) {
    app.open(url);
    settle(app);
    relaid(app);
    assert_eq!(page_text(app).trim(), want, "{url}");
}

fn toggle(app: &mut App, want: &str) {
    key(app, "C-S-j");
    settle(app);
    relaid(app);
    assert_eq!(page_text(app).trim(), want);
}

#[test]
fn site_follows_the_final_scheme_and_host_only() {
    let alternate = "https://example.org:444/app";
    let plain = "http://example.org/app";
    let back = "https://other.example/back";
    let away = "https://example.org/away";
    let mut app = app_over(Arc::new(
        Table::default()
            .page(A, "text/html", APP)
            .page(B, "text/html", APP)
            .page(alternate, "text/html", APP)
            .page(plain, "text/html", APP)
            .redirect(back, A)
            .redirect(away, B),
    ));
    app.script = true;
    visit(&mut app, back, "on");
    toggle(&mut app, "off\n!");
    assert!(notes(&mut app).contains("script off for https://example.org"));
    visit(&mut app, away, "on");
    visit(&mut app, plain, "on");
    visit(&mut app, alternate, "off\n!");
    visit(&mut app, back, "off\n!");
    toggle(&mut app, "on");
    visit(&mut app, alternate, "on");
}

#[test]
fn disable_before_gather_and_keep_the_flag_closed() {
    let markup = format!("{APP}<script src=/extra></script>");
    let table = Arc::new(Table::default().page(A, "text/html", &markup).page(
        "https://example.org/extra",
        "text/javascript",
        "0",
    ));
    let mut app = app_over(table.clone());
    visit(&mut app, A, "off\n!");
    toggle(&mut app, "off\n!");
    assert_eq!(table.urls(), [A]);
    assert!(!app.script);
    app.script = true;
    key(&mut app, "C-r");
    settle(&mut app);
    toggle(&mut app, "off\n!");
    assert_eq!(table.urls(), [A, A, "https://example.org/extra", A]);
    assert!(app.current.doc.script.is_none());
}

#[test]
fn a_parked_session_on_the_same_site_cannot_resume() {
    let table = Arc::new(
        Table::default()
            .page(A, "text/html", APP)
            .page(B, "text/html", APP),
    );
    let mut app = app_over(table.clone());
    app.script = true;
    visit(&mut app, A, "on");
    key(&mut app, "C-t");
    visit(&mut app, B, "on");
    key(&mut app, "C-t");
    visit(&mut app, A, "on");
    toggle(&mut app, "off\n!");
    key(&mut app, "C-1");
    settle(&mut app);
    assert_eq!(page_text(&app).trim(), "off\n!");
    key(&mut app, "C-2");
    settle(&mut app);
    assert_eq!(page_text(&app).trim(), "on");
    assert!(app.current.doc.script.is_some());
    assert_eq!(table.urls(), [A, B, A, A, A]);
}

#[test]
fn separate_choices_in_private_windows() {
    let mut app = app_over(Arc::new(Table::default().page(A, "text/html", APP).page(
        B,
        "text/html",
        APP,
    )));
    app.script = true;
    visit(&mut app, A, "on");
    toggle(&mut app, "off\n!");
    key(&mut app, "C-S-p");
    visit(&mut app, A, "on");
    visit(&mut app, B, "on");
    toggle(&mut app, "off\n!");
    key(&mut app, "C-S-p");
    visit(&mut app, A, "off\n!");
    visit(&mut app, B, "on");
}

#[test]
fn toggling_cancels_an_active_click() {
    let markup = r#"<p id=x>off</p><script>
        const x=document.getElementById('x');
        x.textContent='on';
        x.addEventListener('click',()=>{x.textContent='never';while(true){}});
        </script>"#;
    let mut app = app_over(Arc::new(Table::default().page(A, "text/html", markup)));
    app.script = true;
    visit(&mut app, A, "on");
    app.click_at(point(&app, 0, 1), 5000);
    assert!(app.current.task.is_some());
    super::scripts::advance_past_warning(&mut app);
    app.poll(0);
    assert!(app.slow);
    key(&mut app, "C-S-j");
    assert!(app.current.task.is_none());
    settle(&mut app);
    assert_eq!(page_text(&app).trim(), "off");
}

#[test]
fn toggling_never_implies_resend() {
    let form = "<form method=post action=/submit><input type=submit id=go></form>";
    let table = Arc::new(Table::default().page(A, "text/html", form).reply(
        "POST https://example.org/submit",
        200,
        &[("content-type", "text/html")],
        APP.as_bytes(),
    ));
    let mut app = app_over(table.clone());
    app.script = true;
    app.open(A);
    settle(&mut app);
    let at = on_control(&app, by_id(&app, "go"));
    app.mouse(PointerPhase::Press, at, false);
    app.mouse(PointerPhase::Release, at, false);
    settle(&mut app);
    assert_eq!(page_text(&app).trim(), "on");
    key(&mut app, "C-S-j");
    assert_eq!(app.status_text(), RESEND_PROMPT);
    assert!(app.loading.is_none());
    key(&mut app, "x");
    assert_eq!(table.posts.lock().unwrap().len(), 1);
    key(&mut app, "C-r");
    key(&mut app, "Return");
    settle(&mut app);
    assert_eq!(page_text(&app).trim(), "off\n!");
}

#[test]
fn no_switch_overrides_document_policy() {
    let table = Arc::new(Table::default().reply(
        A,
        200,
        &[
            ("content-type", "text/html"),
            ("content-security-policy", "script-src 'none'"),
        ],
        APP.as_bytes(),
    ));
    let mut app = app_over(table);
    app.script = true;
    key(&mut app, "C-S-j");
    assert!(app.status_text().contains("Open a page"));
    visit(&mut app, A, "off\n!");
    toggle(&mut app, "off\n!");
    toggle(&mut app, "off\n!");
    assert!(app.current.doc.script.is_none());
}

#[test]
fn a_late_external_source_cannot_restore_scripts() {
    let next = "https://example.org/next";
    let late = "https://example.org/late";
    let later = "https://example.org/later";
    let table = Table::default()
        .page(A, "text/html", APP)
        .page(
            next,
            "text/html",
            "<script src=/late></script><script src=/later></script>",
        )
        .page(late, "text/javascript", "0")
        .page(later, "text/javascript", "document.title='stale'");
    let (gate, release) = gate(table, &[late]);
    let mut app = app_over(gate.clone());
    app.script = true;
    visit(&mut app, A, "on");
    app.open(next);
    wait(&mut app, |_| out(&gate) == 4);
    key(&mut app, "C-S-j");
    release.send(()).unwrap();
    settle(&mut app);
    idle(&app);
    let mut requests = started(&gate);
    requests.get_mut(2..4).unwrap().sort();
    assert_eq!(requests, [A, next, late, later, A]);
    assert_eq!(page_text(&app).trim(), "off\n!");
    assert!(app.current.doc.script.is_none());
}

#[test]
fn a_refused_reload_restores_the_address_of_the_visible_page() {
    let table = Table::default()
        .page(A, "text/html", APP)
        .page(B, "text/html", APP);
    let (gate, release) = gate(table, &[B]);
    let mut app = app_over(gate.clone());
    app.script = true;
    visit(&mut app, A, "on");
    app.open(B);
    wait(&mut app, |_| out(&gate) == 2);
    assert_eq!(app.address.text(), B);
    app.workers.fetch_add(MAX_WORKERS, Ordering::SeqCst);
    key(&mut app, "C-S-j");
    app.workers.fetch_sub(MAX_WORKERS, Ordering::SeqCst);
    release.send(()).unwrap();
    idle(&app);
    assert!(app.loading.is_none());
    assert_eq!(app.address.text(), A);
    assert!(!app.current.doc.script.as_ref().unwrap().running());
}

#[test]
fn a_refused_preference_keeps_the_reader_view() {
    let mut app = app_over(Arc::new(story()));
    app.script = true;
    typed(&mut app, "example.org/story");
    key(&mut app, "C-M-r");
    settle(&mut app);
    assert!(app.reading.is_some());
    let held = app
        .window_budget
        .charge(app.window_budget.limit() - app.window_budget.used())
        .unwrap();
    key(&mut app, "C-S-j");
    drop(held);
    assert!(app.reading.is_some());
    key(&mut app, "C-S-j");
    settle(&mut app);
    assert!(app.reading.is_none());
    assert!(notes(&mut app).contains("script off for https://example.org"));
}
