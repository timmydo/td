use super::*;

fn page(markup: &str) -> App {
    let mut app = app_over(Arc::new(Table::default().page(
        "https://example.org/",
        "text/html",
        markup,
    )));
    app.script = true;
    app.open("https://example.org/");
    settle(&mut app);
    relaid(&mut app);
    assert_eq!(app.focus, Focus::Page);
    app
}

fn drain(app: &mut App) {
    wait(app, |app| app.current.task.is_none());
    relaid(app);
}

#[test]
fn queued_page_keys_run_in_order_and_capture_repeat() {
    let mut app = page(
        r#"<p id=t>.</p><script>
        let t=document.getElementById("t");
        document.addEventListener("keydown",e=>{
            if(e.target!==document || !e.isTrusted || !e.cancelable || !e.bubbles ||
               e.code!=="" || e.altKey || e.ctrlKey || e.metaKey) throw 1;
            t.textContent+=e.key;
            if(e.repeat)t.textContent+='*';
            queueMicrotask(()=>t.textContent+='/');
        });
    </script>"#,
    );
    key(&mut app, "a");
    key(&mut app, "é");
    app.input(
        Input::Key {
            chord: "z",
            repeat: true,
        },
        &mut Board::default(),
    );
    drain(&mut app);
    assert_eq!(page_text(&app).trim(), ".a/é/z*/");
}

#[test]
fn a_cancelled_key_does_not_scroll() {
    let mut app = page(
        r#"<body style="height:5000px"><p id=t>.</p>
        <script>let first=true;
        window.addEventListener("keydown",e=>{
            const t=document.getElementById('t');
            t.textContent=e.key;
            if(first){ e.preventDefault();first=false }
        });</script>"#,
    );
    key(&mut app, "Down");
    drain(&mut app);
    assert_eq!(app.current.view.y, 0);
    assert_eq!(page_text(&app).trim(), "ArrowDown");
    key(&mut app, "Down");
    drain(&mut app);
    assert!(app.current.view.y > 0);
}

#[test]
fn shortcuts_address_and_private_field_keys_never_reach_the_page() {
    let mut app = page(
        r#"<p id=t>.</p><input type=password><input autocomplete=one-time-code>
        <script>document.addEventListener('keydown',()=>document.getElementById('t').textContent='leaked')</script>"#,
    );
    for chord in [
        "C-l", "x", "Escape", "/", "x", "Escape", "Tab", "x", "Tab", "x", "Tab", "C-f", "x",
        "Escape",
    ] {
        key(&mut app, chord);
        assert!(app.current.task.is_none(), "{chord}");
    }
    assert!(!page_text(&app).contains("leaked"));
}

#[test]
fn a_link_receives_its_own_key_and_removal_discards_stale_queue_entries() {
    let mut app = page(
        r#"<p id=t>.</p><a href=/next>page</a>
        <script>
            const t=document.getElementById('t');
            const link=document.querySelector('a');
            document.addEventListener('keydown',e=>{
                t.textContent+=e.target===link?e.key:'wrong';
                link.parentNode.removeChild(link);
            });
        </script>"#,
    );
    key(&mut app, "Tab");
    key(&mut app, "b");
    key(&mut app, "c");
    drain(&mut app);
    assert_eq!(page_text(&app).trim(), ".b");
}

#[test]
fn escape_cancels_the_running_key_and_followups() {
    let mut app = page(
        r#"<p id=t>before</p>
        <script>window.addEventListener('keydown',()=>{document.getElementById('t').textContent='late';while(true){}});</script>"#,
    );
    key(&mut app, "a");
    assert!(app.current.task.is_some());
    key(&mut app, "b");
    key(&mut app, "Escape");
    drain(&mut app);
    assert_eq!(page_text(&app).trim(), "before");
    assert!(!app.current.doc.script.as_ref().unwrap().running());
}

#[test]
fn page_keys_are_bounded_and_an_editor_takes_priority() {
    let html = r#"<p id=t>.</p><script>
        let count=0;
        document.addEventListener('keydown',()=>document.getElementById('t').textContent=String(++count));
    </script>"#;
    let mut app = page(html);
    for _ in 0..36 {
        key(&mut app, "x");
    }
    assert!(app.status_text().contains("queue full"));
    drain(&mut app);
    assert_eq!(page_text(&app).trim(), "33");
    key(&mut app, "a");
    key(&mut app, "b");
    key(&mut app, "C-l");
    key(&mut app, "c");
    drain(&mut app);
    assert_eq!(page_text(&app).trim(), "34");
    assert_eq!(app.address.text(), "c");
}

#[test]
fn losing_window_focus_discards_waiting_keys_and_scroll() {
    let mut app = page(
        r#"<body style="height:5000px"><p id=t>.</p>
       <script>let t=document.getElementById("t");document.addEventListener("keydown",e=>t.textContent+=e.key)</script>"#,
    );
    key(&mut app, "Down");
    key(&mut app, "x");
    app.input(Input::Focus(false), &mut Board::default());
    drain(&mut app);
    assert_eq!(page_text(&app).trim(), ".ArrowDown");
    assert_eq!(app.current.view.y, 0);
}

#[test]
fn a_late_default_scroll_requests_a_fresh_paint() {
    let mut app = page(r#"<body style="height:5000px"><p>.</p><script>0</script>"#);
    for chord in ["Down", "space", "S-space", " "] {
        let before = app.current.view.y;
        key(&mut app, chord);
        app.redraw = false;
        drain(&mut app);
        assert_ne!(app.current.view.y, before, "{chord}");
        assert!(app.redraw, "{chord}");
    }
}

#[test]
fn explicit_shift_space_and_a_key_overtaking_a_queued_click() {
    let mut app = page(
        r#"<body style="height:5000px"><p id=t>.</p>
        <script>
        const t=document.getElementById('t');
        document.addEventListener('keydown', e=>{
            e.preventDefault();
            t.textContent+=e.key===' '?(e.shiftKey?'S':'s'):e.key;
        });
        document.addEventListener('click',()=>t.textContent+='!');
    </script>"#,
    );
    key(&mut app, "a");
    app.click_at(point(&app, 0, 0), 5000);
    key(&mut app, "Down");
    assert_eq!(app.current.view.y, 0);
    for chord in ["space", "S-space", " "] {
        key(&mut app, chord);
    }
    drain(&mut app);
    assert_eq!(page_text(&app).trim(), ".aArrowDownsSs");
    assert_eq!(app.current.view.y, 0);
}

#[test]
fn a_queued_field_click_does_not_turn_the_next_key_into_a_document_key() {
    let mut app = page(
        r#"<input id=q type=password><p id=t>.</p>
        <script>document.addEventListener('keydown', e=>{
            if(e.key!=='a')document.getElementById('t').textContent='leaked';
        });</script>"#,
    );
    key(&mut app, "a");
    app.click_at(on_control(&app, by_id(&app, "q")), 5000);
    for chord in ["n", "N", "/", "?", "Backspace", "Delete", "Return", "x"] {
        key(&mut app, chord);
        assert_eq!(app.focus, Focus::Page, "{chord}");
        assert!(app.status_text().contains("take focus"), "{chord}");
    }
    app.input(Input::Paste("secret"), &mut Board::default());
    assert_eq!(app.focus, Focus::Page);
    drain(&mut app);
    assert!(!page_text(&app).contains("leaked"));
    assert!(app.current.field.as_ref().unwrap().password);
}
