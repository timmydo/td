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
    assert!(app.current.task.is_some());
    let deadline = Instant::now() + WAIT;
    while app.current.task.is_some() {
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
    assert!(app.current.task.is_some());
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
        assert!(app.current.task.is_some());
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

#[test]
fn a_ready_timer_reaches_the_window() {
    let (mut app,_)=visit(true,200,HTML,"<p id=t>before</p><script>setTimeout(()=>document.querySelector('#t').textContent='after',0)</script>");
    for _ in 0..3 {
        drained(&app.renderer);
        app.poll(0);
    }
    assert_eq!(page_text(&app).trim(), "after");
}

#[test]
fn an_occluded_link_neither_previews_nor_keeps_password_focus() {
    use td_page::controls::State;
    let (mut app, _) = visit(true,200,HTML,"<div style='position:relative;height:60px'><a href=/a>link</a><div id=top style='position:absolute;inset:0;z-index:1'></div></div><input id=p type=password value=pw><script>1</script>");
    let at = point(&app, 0, 1);
    let field = by_id(&app, "p");
    key(&mut app, "Tab");
    key(&mut app, "Tab");
    key(&mut app, "C-S-h");
    assert!(app.current.forms.editing(field).is_some());
    app.motion(Some(at));
    let hover = app.hover;
    dispatch(&mut app);
    assert!(app.current.forms.editing(field).is_none());
    assert!(hover.is_none());
}

fn timer_page(source: &str) -> App {
    let (app, _) = visit(
        true,
        200,
        HTML,
        &format!("<p id=t>start</p><script>const t=document.getElementById('t');{source}</script>"),
    );
    app
}

fn await_text(app: &mut App, expected: &str) {
    let deadline = Instant::now() + WAIT;
    while page_text(app).trim() != expected {
        assert!(
            Instant::now() < deadline,
            "wanted {expected}, got {}",
            page_text(app)
        );
        app.poll(0);
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn timers_publish_their_mutations_and_microtasks() {
    let mut app = timer_page(
        "
        const handle=setTimeout(()=>{t.textContent='cancelled'},0);
        clearTimeout(handle);
        let calls=0;
        setTimeout(()=>{
            const id=setInterval(()=>{
                calls++;
                if(calls===2){
                    clearInterval(id);
                    queueMicrotask(()=>{t.textContent+=' done'});
                }
            },5);
        },20);
    ",
    );
    await_text(&mut app, "start done");
    assert!(app.current.task.is_none() && app.timer_wait().is_none());
}

#[test]
fn escape_stops_a_future_callback() {
    let mut app = timer_page("setTimeout(()=>{t.textContent='later'},60000)");
    assert!(app.timer_wait().is_some());
    key(&mut app, "Escape");
    assert_eq!(app.status_text(), "script stopped");
    assert!(app.timer_wait().is_none());
    assert!(!app.current.doc.script.as_ref().unwrap().running());
}

#[test]
fn a_timer_waits_while_a_pointer_is_down() {
    let mut app = timer_page("setInterval(()=>{},0)");
    let point = point(&app, 0, 1);
    app.mouse(PointerPhase::Press, point, false);
    drained(&app.renderer);
    app.poll(0);
    assert!(app.current.task.is_none() && app.timer_wait().is_none());
    app.mouse(PointerPhase::Release, point, false);
    drained(&app.renderer);
    app.poll(0);
    assert!(app.current.task.is_some());
    key(&mut app, "Escape");
    assert!(app.current.task.is_none());
}

#[test]
fn a_click_arriving_during_a_timer_runs_after_it() {
    let mut app=timer_page("let timer=setInterval(()=>{},0);t.addEventListener('click',()=>{clearInterval(timer);setTimeout(()=>{t.textContent='clicked'},0)})");
    assert!(app.current.task.is_some());
    app.click_at(point(&app, 0, 1), 4000);
    await_text(&mut app, "clicked");
    assert!(app.current.task.is_none() && app.timer_wait().is_none());
}

#[test]
fn a_timer_losing_its_page_cannot_replace_the_next_one() {
    let mut app = timer_page("setTimeout(()=>{t.textContent='old';while(true){}},0)");
    assert!(app.current.task.is_some());
    app.open("https://example.org/");
    settle(&mut app);
    drained(&app.renderer);
    app.poll(0);
    assert_eq!(app.current.doc.title.as_deref(), Some("Home"));
    assert!(app.current.task.is_none() && app.timer_wait().is_none());
}

#[test]
fn prompts_cancel_in_flight_tasks_before_the_next_poll() {
    let mut app = timer_page("setInterval(()=>{},0)");
    assert!(app.current.task.is_some());
    app.ask_resend(Motion::Reload);
    app.let_pending_go();
    assert!(app.current.task.is_none());
    assert!(!app.current.doc.script.as_ref().unwrap().running());

    let (mut app, _) = visit(
        true,
        200,
        HTML,
        "<form action='http://example.org/plain' id=f><input name=x></form>\
         <script>setInterval(()=>{},0)</script>",
    );
    assert!(app.current.task.is_some());
    app.submit_form(by_id(&app, "f"), None);
    assert!(app.current.pending.is_some());
    assert!(app.current.task.is_none());
}

#[test]
fn choosers_do_not_admit_new_clicks_or_timers() {
    for delay in [0, 60000] {
        let (mut app, _) = visit(
            true,
            200,
            HTML,
            &format!(
                "<p>Click</p><input id=f type=file><script>setInterval(()=>{{}},{delay})</script>"
            ),
        );
        app.picker = Chooser::answering(vec![Answer::WaitGone]);
        let active = delay == 0;
        assert_eq!(app.current.task.is_some(), active);
        app.choose_files(by_id(&app, "f"));
        assert!(app.current.picking.is_some());
        assert!(app.current.task.is_none() && app.timer_wait().is_none());
        app.click_at(point(&app, 0, 1), 4000);
        assert!(app.current.task.is_none());
        assert_eq!(app.current.doc.script.as_ref().unwrap().running(), !active);
        key(&mut app, "Escape");
        assert_eq!(app.timer_wait().is_some(), !active);
    }
}

#[test]
fn importing_bookmarks_pauses_the_page_too() {
    for delay in [0, 60000] {
        let dir = td_fs::TempDir::new("td-web-script-import").unwrap();
        let table = Arc::new(site().page(
            HERE,
            "text/html",
            &format!("<p>Click</p><script>setInterval(()=>{{}},{delay})</script>"),
        ));
        let mut app = app_with_profile(table, &dir);
        app.script = true;
        app.open(HERE);
        settle(&mut app);
        app.picker = Chooser::answering(vec![Answer::WaitGone]);
        assert_eq!(app.current.task.is_some(), delay == 0);
        app.import_bookmarks();
        assert!(app.importing.is_some());
        assert!(app.current.task.is_none() && app.timer_wait().is_none());
        app.click_at(point(&app, 0, 1), 4000);
        assert!(app.current.task.is_none());
        app.importing = None;
        assert_eq!(app.timer_wait().is_some(), delay != 0);
    }
}

#[test]
fn an_unrelated_timer_preserves_a_filtered_areas_selection() {
    let (mut app, _) = visit(
        true,
        200,
        HTML,
        "<textarea>A&#13;B</textarea>\
        <script>setTimeout(()=>{document.body.className='x'},0)</script>",
    );
    assert!(app.current.task.is_some());
    key(&mut app, "Tab");
    key(&mut app, "Left");
    let caret = app.current.field.as_ref().unwrap().entry.caret();
    drained(&app.renderer);
    app.poll(0);
    assert_eq!(app.current.field.as_ref().unwrap().entry.caret(), caret);
}

#[test]
fn a_timer_updates_a_focused_area_without_overwriting_edits() {
    for edited in [false, true] {
        let (mut app, _) = visit(
            true,
            200,
            HTML,
            "<textarea id=f>old</textarea><script>\
            setTimeout(()=>{document.querySelector('textarea').textContent='new'},0)</script>",
        );
        let field = by_id(&app, "f");
        assert!(app.current.task.is_some());
        key(&mut app, "Tab");
        if edited {
            key(&mut app, "x");
        }
        drained(&app.renderer);
        app.poll(0);
        assert_eq!(app.focused(), Some(field));
        assert_eq!(
            app.current.field.as_ref().unwrap().entry.text(),
            if edited { "oldx" } else { "new" }
        );
    }
}

#[test]
fn a_changed_timer_hit_drops_a_queued_click_and_hidden_focus() {
    let (mut app,_) = visit(true,200,HTML,"<p id=t>before</p><input id=f><p>after</p><script>\
        document.addEventListener('click',()=>{document.querySelector('p').textContent='clicked'});\
        setTimeout(()=>{document.querySelector('p').textContent='';document.querySelector('input').className='off'},0)\
        </script><style>.off { display:none }</style>");
    assert!(app.current.task.is_some());
    key(&mut app, "Tab");
    assert!(app.current.field.is_some());
    app.click_at(point(&app, 0, 1), 4000);
    drained(&app.renderer);
    app.poll(0);
    assert!(app.current.task.is_none());
    assert!(app.current.field.is_none());
    assert_eq!(page_text(&app).trim(), "after");
}

#[test]
fn timers_wake_the_window_only_on_the_shown_tab() {
    for delay in [0, 60000] {
        let mut app = timer_page(&format!("setInterval(()=>{{}},{delay})"));
        if delay != 0 {
            app.current.doc.script.as_mut().unwrap().schedule(Some(100));
            assert!(app.wait_ms(0) <= 100);
            app.current
                .doc
                .script
                .as_mut()
                .unwrap()
                .schedule(Some(60000));
        }
        key(&mut app, "C-t");
        assert!(app.timer_wait().is_none());
        key(&mut app, "C-1");
        relaid(&mut app);
        assert!(app.current.task.is_none());
        assert_eq!(app.timer_wait().is_some(), delay != 0);
    }
}
