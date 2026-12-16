use super::*;

const HERE: &str = "https://example.org/script";
const MARKUP: &str =
    "<!doctype html><p id=t>before</p><script>document.getElementById('t').textContent='after';</script>";
const HTML: &[(&str, &str)] = &[("content-type", "text/html")];

fn visit(script: bool, status: u16, headers: &[(&str, &str)], body: &str) -> (App, Arc<Table>) {
    let table = Arc::new(site().reply(HERE, status, headers, body.as_bytes()));
    let mut app = app_over(table.clone());
    app.script = script;
    app.open(HERE);
    settle(&mut app);
    relaid(&mut app);
    (app, table)
}

fn dispatch(app: &mut App) {
    app.click_at(point(app, 0, 1), 5000);
    assert!(app.current.click.is_some());
    let deadline = Instant::now() + WAIT;
    while app.current.click.is_some() {
        assert!(Instant::now() < deadline, "click not answered");
        app.poll(0);
        std::thread::sleep(Duration::from_millis(2));
    }
    settle(app);
    relaid(app);
}

#[test]
fn opt_in_requires_unambiguous_html_without_policy() {
    let (app, _) = visit(true, 200, HTML, MARKUP);
    assert!(app.current.doc.script.is_some());
    assert_eq!(page_text(&app).trim(), "after");
    for (script, status, headers) in [
        (false, 200, HTML),
        (true, 206, HTML),
        (true, 200, &[]),
        (true, 200, &[("content-type", "application/xhtml+xml")]),
        (
            true,
            200,
            &[("content-type", "text/html"), ("content-type", "text/html")],
        ),
        (
            true,
            200,
            &[
                ("content-type", "text/html"),
                ("content-security-policy", ""),
            ],
        ),
        (
            true,
            200,
            &[
                ("content-type", "text/html"),
                ("Content-Security-Policy", "script-src *"),
            ],
        ),
        (
            true,
            200,
            &[
                ("content-type", "text/html"),
                ("content-range", "bytes 0-99/200"),
            ],
        ),
    ] {
        let (app, _) = visit(script, status, headers, MARKUP);
        assert!(app.current.doc.script.is_none(), "{headers:?}");
        assert_eq!(page_text(&app).trim(), "before", "{headers:?}");
    }
    let meta =
        format!("{MARKUP}<meta http-equiv=Content-Security-Policy content=\"default-src *\">");
    let (app, _) = visit(true, 200, HTML, &meta);
    assert!(app.current.doc.script.is_none());
    assert_eq!(page_text(&app).trim(), "before");
}

#[test]
fn inline_tasks_update_text_and_style_without_requests() {
    let (mut app, table) = visit(
        true,
        200,
        HTML,
        r#"
        <link rel=stylesheet href="/theme">
        <style>.hide{display:none} p{background-image:url(/bg)}</style>
        <p id=t>before</p><p id=u>visible</p><img src=/image>
        <script src=/external></script>
        <script>
        const t=document.getElementById('t');
        if(typeof fetch==='undefined' && typeof document.cookie==='undefined') {
            Promise.resolve().then(()=>{t.textContent='ready'});
        }
        </script>
        <script>
        if(t.textContent==='ready')t.addEventListener('click',e=>{
            if(e.target===t){
                document.getElementById('u').classList.add('hide');
                Promise.resolve().then(()=>{t.textContent='clicked'});
            }
        });
        </script>"#,
    );
    assert!(page_text(&app).contains("ready"));
    assert!(page_text(&app).contains("visible"));
    resize(&mut app, 640);
    dispatch(&mut app);
    assert!(page_text(&app).contains("clicked"));
    assert!(!page_text(&app).contains("visible"));
    assert!(app.current.pictures.is_none() && app.current.fonts.is_none());
    assert_eq!(table.sent().len(), 1);
}

#[test]
fn link_default_requires_a_live_target_and_an_uncancelled_click() {
    for (listener, followed) in [
        ("e.preventDefault()", false),
        ("document.body.textContent='gone'", false),
        ("", true),
    ] {
        let markup=format!("<a href=/a id=t>link</a><script>const t=document.getElementById('t');t.addEventListener('click',e=>{{{listener}}});</script>");
        let (mut app, table) = visit(true, 200, HTML, &markup);
        dispatch(&mut app);
        assert_eq!(
            table.sent().len(),
            if followed { 2 } else { 1 },
            "{listener}"
        );
        if listener.starts_with("document") {
            assert_eq!(page_text(&app).trim(), "gone")
        }
    }
}

#[test]
fn stopping_a_click_keeps_the_last_snapshot_and_discards_its_action() {
    let (mut app,table)=visit(true,200,HTML,"<a href=/a>link</a><script>document.addEventListener('click',()=>{document.body.textContent='gone';while(true){}})</script>");
    app.click_at(point(&app, 0, 1), 5000);
    assert!(app.current.click.is_some());
    key(&mut app, "Escape");
    assert_eq!(app.status_text(), "script stopped");
    drained(&app.renderer);
    app.poll(0);
    assert_eq!(page_text(&app).trim(), "link");
    assert!(!app.current.doc.script.as_ref().unwrap().running());
    assert_eq!(table.sent().len(), 1);
}

#[test]
fn downgrade_of_a_scripted_form_waits_without_a_password() {
    let (mut app,table)=visit(true,200,HTML,"<form id=f action=http://localhost/submit><input name=plain value=test></form><script>1</script>");
    app.submit_form(by_id(&app, "f"), None);
    assert!(app.prompted());
    assert!(app.status_text().contains("unencrypted"));
    key(&mut app, "Escape");
    assert!(app.loading.is_none());
    assert_eq!(table.sent().len(), 1);
}

#[test]
fn a_hit_on_an_overlay_does_not_follow_the_link_under_it() {
    let (mut app,table)=visit(true,200,HTML,"<div style='position:relative;height:60px'><a href=/a>link</a><div id=top style='position:absolute;inset:0;z-index:1'></div></div><script>document.getElementById('top').addEventListener('click',e=>{e.target.textContent='overlay'})</script>");
    dispatch(&mut app);
    assert!(page_text(&app).contains("overlay"));
    let (x, y) = point(&app, 0, 1);
    app.middle(x, y);
    assert_eq!(app.tabs.len(), 1);
    assert_eq!(table.sent().len(), 1);
}

#[test]
fn a_script_timeout_does_not_publish_partial_mutations() {
    let (app, _) = visit(
        true,
        200,
        HTML,
        "<p>before</p><script>document.body.textContent='never';while(true){}</script>",
    );
    assert_eq!(page_text(&app).trim(), "before");
    assert!(app.current.doc.script.is_none());
}

#[test]
fn truncated_markup_never_runs_even_an_earlier_script() {
    let large = format!("{MARKUP}<!--{}", "a".repeat(document::MAX_MARKUP));
    let (app, _) = visit(true, 200, HTML, &large);
    assert!(app.current.doc.script.is_none());
    assert_eq!(page_text(&app).trim(), "before");
}

#[test]
fn a_click_replacing_the_snapshot_blurs_the_password_editor() {
    use td_page::controls::State;
    let (mut app, _) = visit(true, 200, HTML, "<p id=t>click</p><input id=p type=password value=pw><script>document.getElementById('t').addEventListener('click',e=>{e.target.textContent='updated'})</script>");
    let p = by_id(&app, "p");
    key(&mut app, "Tab");
    assert_eq!(app.focused(), Some(p));
    key(&mut app, "C-S-h");
    assert!(app.current.forms.editing(p).is_some());
    dispatch(&mut app);
    assert!(page_text(&app).contains("updated"));
    assert_eq!(app.focused(), None);
    assert!(app.current.forms.editing(p).is_none());
}

#[test]
fn the_original_source_stays_inert_even_when_reloaded() {
    let (mut app, table) = visit(true, 200, HTML, MARKUP);
    key(&mut app, "C-u");
    settle(&mut app);
    assert_eq!(table.sent().len(), 1);
    assert_eq!(page_text(&app), MARKUP);
    key(&mut app, "C-r");
    settle(&mut app);
    assert_eq!(table.sent().len(), 2);
    assert_eq!(page_text(&app), MARKUP);
    assert!(app.current.doc.script.is_none());
}

#[test]
fn an_encoding_override_never_enables_scripts() {
    let (mut app, _) = visit(true, 200, HTML, MARKUP);
    key(&mut app, "C-S-e");
    for c in "utf-8".chars() {
        key(&mut app, &c.to_string());
    }
    key(&mut app, "Return");
    settle(&mut app);
    assert!(app.current.doc.script.is_none());
    assert_eq!(page_text(&app).trim(), "before");
}

#[test]
fn a_click_while_styles_are_off_preserves_the_style_toggle() {
    let (mut app,_)=visit(true,200,HTML,"<style>.hide{display:none}</style><p>click</p><p id=u>visible</p><script>document.addEventListener('click',()=>document.getElementById('u').classList.add('hide'))</script>");
    key(&mut app, "F9");
    relaid(&mut app);
    dispatch(&mut app);
    assert!(page_text(&app).contains("visible"));
    key(&mut app, "F9");
    relaid(&mut app);
    assert!(!page_text(&app).contains("visible"));
}

#[test]
fn empty_space_dispatches_to_the_document() {
    let (mut app,_)=visit(true,200,HTML,"<p>before</p><script>document.addEventListener('click',()=>{document.body.textContent='after'})</script>");
    let pane = app.pane().rect;
    app.click_at((pane.x + 2, pane.y + 250), 5000);
    drained(&app.renderer);
    app.poll(0);
    assert_eq!(page_text(&app).trim(), "after");
}

#[test]
fn a_middle_press_or_fragment_navigation_supersedes_a_click() {
    for middle in [true, false] {
        let (mut app, table) = visit(
            true,
            200,
            HTML,
            "<a href=/a id=t>link</a><script>1</script>",
        );
        app.click_at(point(&app, 0, 1), 5000);
        assert!(app.current.click.is_some());
        if middle {
            app.middle(0, 0);
        } else {
            app.open("https://example.org/script#t");
        }
        drained(&app.renderer);
        app.poll(0);
        assert!(app.loading.is_none());
        assert_eq!(table.sent().len(), 1);
    }
}

#[test]
fn a_relayout_to_text_or_the_resource_notice_releases_the_session() {
    for refused in [false, true] {
        let (mut app, _) = visit(true, 200, HTML, MARKUP);
        let made = if refused {
            Err(Refusal::Limit("memory"))
        } else {
            let (mut text, _) = visit(false, 200, &[("content-type", "text/plain")], "text");
            let Body::Page(page) = std::mem::replace(&mut text.current.doc.body, Body::Blank)
            else {
                panic!("expected a text page")
            };
            Ok(page)
        };
        let (_, cancel, answer) = app.renderer.relayout_parts(&app.window_budget).unwrap();
        *answer.lock().unwrap() = Some(made);
        app.current.relayout = Some(Relayout {
            answer,
            cancel,
            top: None,
            focused: None,
            want: app.want(),
            let_go: refused,
        });
        app.poll(0);
        assert!(!app.current.doc.script.as_ref().is_some_and(|s| s.running()));
    }
}
