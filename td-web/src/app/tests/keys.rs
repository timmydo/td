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
        "C-g", "Escape", "C-S-g", "Escape", "F3", "Escape", "S-F3", "Escape", "C-l", "x", "Escape",
        "/", "x", "Escape", "Tab", "x", "Tab", "x", "Tab", "C-f", "x", "Escape",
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
    let mut app =
        page(r#"<body style="height:5000px"><p>.</p><script>document.onkeydown=()=>{}</script>"#);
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
    for chord in [
        "n",
        "N",
        "/",
        "?",
        "Backspace",
        "Delete",
        "Return",
        "x",
        "C-S-h",
        "S-Up",
        "S-Down",
        "C-Home",
        "C-End",
        "C-S-Home",
        "C-S-End",
        "S-n",
    ] {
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

#[test]
fn public_edits_run_after_keydown_publish_and_commit_on_tab() {
    use td_page::controls::Public;
    let mut app = page(
        r#"<input id=q type=search maxlength=4><input type=password><p id=t>.</p>
        <script>
        const t=document.getElementById('t'), q=document.getElementById('q');
        q.value='S';
        document.addEventListener('keydown',e=>{
            t.textContent+=e.key;
            if(e.key==='n')e.preventDefault();
        });
        q.addEventListener('input',e=>{
            t.textContent+='='+(e.data || '-')+':'+q.value+'/';
            if(q.value==='Sa')q.value='AB';
        });
        q.addEventListener('change',e=>t.textContent+='!'+e.target.value);
    </script>"#,
    );
    key(&mut app, "Tab");
    assert_eq!(app.current.field.as_ref().unwrap().entry.text(), "S");
    let q = by_id(&app, "q");
    for k in ["a", "n", "é", "Backspace", "?"] {
        key(&mut app, k);
    }
    drain(&mut app);
    assert_eq!(app.current.field.as_ref().unwrap().entry.text(), "AB?");
    assert_eq!(laid(&app).tree().public(q), Some(Public::Text("AB?")));
    key(&mut app, "Tab");
    key(&mut app, "x");
    drain(&mut app);
    assert!(
        page_text(&app).contains(".a=a:Sa/né=é:ABé/Backspace=-:AB/?=?:AB?/!AB?"),
        "{}",
        page_text(&app)
    );
}

#[test]
fn public_checkboxes_start_from_the_projection_and_click_can_cancel() {
    use td_page::controls::Public;
    let mut app = page(
        r#"<input id=q type=checkbox><p id=t>.</p><script>
        const q=document.getElementById('q'), t=document.getElementById('t');
        q.checked=true;
        q.addEventListener('input',e=>t.textContent+=q.checked?'1':'0');
        q.addEventListener('change',e=>t.textContent+='!');
        let first=true;
        q.addEventListener('click',e=>{if(first)e.preventDefault();first=false;});
    </script>"#,
    );
    let q = by_id(&app, "q");
    key(&mut app, "Tab");
    key(&mut app, "space");
    drain(&mut app);
    assert_eq!(laid(&app).tree().public(q), Some(Public::Checkbox(false)));
    for want in [".0!", ".0!1!"] {
        app.click_at(on_control(&app, q), 5000);
        drain(&mut app);
        assert!(page_text(&app).contains(want), "{}", page_text(&app));
    }
    key(&mut app, " ");
    drain(&mut app);
    assert_eq!(laid(&app).tree().public(q), Some(Public::Checkbox(false)));
    assert!(page_text(&app).contains(".0!1!0!"));
}

#[test]
fn public_submission_uses_the_edited_value_without_a_cancelled_key() {
    let start = "https://example.org/";
    let end = "https://example.org/search?q=good";
    let table=Arc::new(Table::default()
        .page(start,"text/html",r#"<form action=/search><input required name=q></form>
        <script>document.addEventListener('keydown',e=>{if(e.key==='x')e.preventDefault()});</script>"#)
        .page(end,"text/html","sent"));
    let mut app = app_over(table.clone());
    app.script = true;
    app.open(start);
    settle(&mut app);
    relaid(&mut app);
    for k in ["Tab", "g", "x", "o", "o", "d"] {
        key(&mut app, k);
    }
    key(&mut app, "Return");
    assert!(app.status_text().contains("press Enter again"));
    assert_eq!(table.urls(), [start]);
    drain(&mut app);
    key(&mut app, "Return");
    settle(&mut app);
    assert_eq!(table.urls(), [start, end]);
}

#[test]
fn pasted_text_stays_in_its_control_and_private_edits_stay_local() {
    let mut app = page(
        r#"<input maxlength=4><input type=password><input autocomplete=username><textarea></textarea><p id=t>.</p>
        <script>document.addEventListener('input',e=>document.getElementById('t').textContent+='['+e.target.value+']')</script>"#,
    );
    for value in ["visible", "secret", "private", "area"] {
        key(&mut app, "Tab");
        drain(&mut app);
        app.input(Input::Paste(value), &mut Board::default());
        drain(&mut app);
    }
    assert!(page_text(&app).contains(".[visi]"), "{}", page_text(&app));
    assert!(!page_text(&app).contains("]["));
}

#[test]
fn public_reset_uses_form_ownership_and_dispatches_no_edit() {
    use td_page::controls::Public;
    let mut app = page(
        r#"<form id=f><input id=q value=a><input type=reset></form>
        <input form=f type=checkbox checked id=c><input id=b value=b><p id=t>.</p>
        <script>
        document.getElementById('q').value='A';
        document.getElementById('c').checked=false;
        document.getElementById('b').value='B';
        document.addEventListener('input',()=>document.getElementById('t').textContent='wrong');
        document.addEventListener('change',()=>document.getElementById('t').textContent='wrong');
    </script>"#,
    );
    for key_name in ["Tab", "Tab", "space"] {
        key(&mut app, key_name);
    }
    drain(&mut app);
    let tree = laid(&app).tree();
    assert_eq!(tree.public(by_id(&app, "q")), Some(Public::Text("a")));
    assert_eq!(tree.public(by_id(&app, "c")), Some(Public::Checkbox(true)));
    assert_eq!(tree.public(by_id(&app, "b")), Some(Public::Text("B")));
    assert!(!page_text(&app).contains("wrong"));
}

#[test]
fn pointer_blur_commits_before_dispatch_and_keeps_the_destination() {
    let mut app = page(
        r#"<input id=q><input id=b type=checkbox><p id=t>.</p><script>
        const t=document.getElementById('t');
        let order='.';
        document.addEventListener('change',e=>{order+='!';if(e.target.checked)t.textContent=order;});
        document.addEventListener('click',e=>order+='*');
    </script>"#,
    );
    key(&mut app, "Tab");
    key(&mut app, "a");
    drain(&mut app);
    let b = by_id(&app, "b");
    app.click_at(on_control(&app, b), 5000);
    drain(&mut app);
    assert!(page_text(&app).contains(".!*!"), "{}", page_text(&app));
}

#[test]
fn removed_control_discards_default_and_queued_keys() {
    let mut app = page(
        r#"<input id=q><input id=b><p id=t>.</p><script>
        const q=document.getElementById('q');
        document.addEventListener('keydown',e=>{
            q.parentNode.removeChild(q);
            document.getElementById('t').textContent+=e.key;
        });
        document.addEventListener('input',()=>document.getElementById('t').textContent='wrong');
    </script>"#,
    );
    for k in ["Tab", "a", "b"] {
        key(&mut app, k);
    }
    drain(&mut app);
    assert!(page_text(&app).contains(".a"), "{}", page_text(&app));
    assert!(!page_text(&app).contains(".ab"));
    assert!(app.current.field.is_none());
}

#[test]
fn replacing_selected_default_text_with_itself_keeps_user_provenance() {
    let mut app = page(
        r#"<input id=q value=x minlength=5><input id=r>
        <script>const q=document.getElementById('q');
        q.oninput=()=>{document.getElementById('r').value=q.validity.tooShort?'short':'wrong'};
        </script>"#,
    );
    for chord in ["Tab", "C-a"] {
        key(&mut app, chord);
    }
    drain(&mut app);
    app.input(Input::Paste("x"), &mut Board::default());
    drain(&mut app);
    let q = by_id(&app, "q");
    let tree = laid(&app).tree();
    assert!(tree.edited_text(q));
    assert_eq!(
        tree.public(by_id(&app, "r")),
        Some(td_page::controls::Public::Text("short"))
    );
    let state = app.current.forms.displayed(tree);
    assert!(td_page::validity::public_error(tree, q, &state).is_some());
}

#[test]
fn explicit_submission_from_the_current_editor_keeps_the_click() {
    let start = "https://example.org/";
    let end = "https://example.org/result?q=a&r=z";
    let table = Arc::new(
        Table::default()
            .page(
                start,
                "text/html",
                r#"
        <form action=/result><input name=q id=q><input name=r id=r></form>
        <script>const q=document.getElementById('q');
        q.onclick=()=>{document.getElementById('r').value="z";q.form.requestSubmit()};
        </script>"#,
            )
            .page(end, "text/html", "sent"),
    );
    let mut app = app_over(table.clone());
    app.script = true;
    app.open(start);
    settle(&mut app);
    relaid(&mut app);
    for chord in ["Tab", "a"] {
        key(&mut app, chord);
    }
    drain(&mut app);
    app.click_at(on_control(&app, by_id(&app, "q")), 5000);
    wait(&mut app, |app| app.current.task.is_none());
    settle(&mut app);
    assert_eq!(table.urls(), [start, end]);
}

#[test]
fn invalid_request_with_public_writes_leaves_checkbox_toggle_alone() {
    let mut app = page(
        r#"<input type=checkbox id=c><form><input required id=q></form>
        <script>const q=document.getElementById('q');
        q.oninvalid=()=>{q.value='fixed'};
        document.getElementById('c').onclick=()=>q.form.requestSubmit();
        </script>"#,
    );
    let c = by_id(&app, "c");
    app.click_at(on_control(&app, c), 5000);
    drain(&mut app);
    let tree = laid(&app).tree();
    assert_eq!(
        tree.public(c),
        Some(td_page::controls::Public::Checkbox(true))
    );
    assert_eq!(
        tree.public(by_id(&app, "q")),
        Some(td_page::controls::Public::Text("fixed"))
    );
}

#[test]
fn assigning_the_same_text_marks_a_value_as_script_written() {
    for measure in ["", "q.getBoundingClientRect();"] {
        let mut app = page(&format!(
            r#"<form><input id=q minlength=5></form>
            <script>const q=document.getElementById('q');q.oninput=()=>{{
                q.value=q.value;
                {measure}
                if(!q.validity.valid)throw 1;
            }};</script>"#
        ));
        let q = by_id(&app, "q");
        key(&mut app, "Tab");
        key(&mut app, "a");
        drain(&mut app);
        let tree = laid(&app).tree();
        assert!(!tree.edited_text(q));
        assert_eq!(tree.public(q), Some(td_page::controls::Public::Text("a")));
        let state = app.current.forms.displayed(tree);
        assert_eq!(td_page::validity::public_error(tree, q, &state), None);
    }
}

#[test]
fn public_length_constraints_distinguish_default_script_and_user_input() {
    let start = "https://example.org/";
    let end = "https://example.org/search?q=x&b=y";
    let table = Arc::new(
        Table::default()
            .page(
                start,
                "text/html",
                r#"<form action=/search><input minlength=5 name=q value=x>
            <input minlength=5 name=b id=b><input type=submit></form>
            <script>document.getElementById('b').value='y';</script>"#,
            )
            .page(end, "text/html", "sent"),
    );
    let mut app = app_over(table.clone());
    app.script = true;
    app.open(start);
    settle(&mut app);
    relaid(&mut app);
    key(&mut app, "Tab");
    key(&mut app, "a");
    drain(&mut app);
    key(&mut app, "Return");
    assert_eq!(table.urls(), [start]);
    assert!(app.status_text().contains("not sent"));
    app.open(start);
    settle(&mut app);
    relaid(&mut app);
    key(&mut app, "Tab");
    key(&mut app, "Return");
    settle(&mut app);
    assert_eq!(table.urls(), [start, start, end]);
}

#[test]
fn reverting_a_public_edit_sends_no_change() {
    let mut app = page(
        r#"<input><input type=password><p id=t>.</p><script>
        document.addEventListener('change',()=>document.getElementById('t').textContent='wrong');
    </script>"#,
    );
    for chord in ["Tab", "a", "Backspace"] {
        key(&mut app, chord);
    }
    drain(&mut app);
    key(&mut app, "Tab");
    drain(&mut app);
    assert!(!page_text(&app).contains("wrong"));
}

#[test]
fn mutating_click_in_the_current_editor_commits_on_blur() {
    let mut app = page(
        r#"<input id=q><p id=t>.</p><script>
        const t=document.getElementById('t');
        document.addEventListener('click',()=>t.textContent+='*');
        document.addEventListener('change',()=>t.textContent+='!');
    </script>"#,
    );
    for chord in ["Tab", "a"] {
        key(&mut app, chord);
    }
    drain(&mut app);
    app.click_at(on_control(&app, by_id(&app, "q")), 5000);
    drain(&mut app);
    assert!(page_text(&app).contains(".*!"), "{}", page_text(&app));
}

#[test]
fn during_task_refocus_uses_the_visible_local_value_for_change() {
    let mut app = page(
        r#"<input id=q value=x><input id=r><p id=t>.</p><script>
        const t=document.getElementById('t');
        document.addEventListener("change",e=>t.textContent+="!"+e.target.value);
    </script>"#,
    );
    key(&mut app, "Tab");
    app.input(Input::Paste("y"), &mut Board::default());
    key(&mut app, "Tab");
    key(&mut app, "S-Tab");
    key(&mut app, "C-a");
    app.input(Input::Paste("x"), &mut Board::default());
    key(&mut app, "Tab");
    drain(&mut app);
    assert!(page_text(&app).contains(".!xy!x"), "{}", page_text(&app));
}

#[test]
fn during_task_a_full_edit_queue_does_not_intercept_scrolling() {
    let mut app =
        page(r#"<body style="height:4000px"><input id=q><input id=r readonly><script>1</script>"#);
    key(&mut app, "Tab");
    for _ in 0..33 {
        app.input(Input::Paste("x"), &mut Board::default());
    }
    key(&mut app, "Tab");
    key(&mut app, "Down");
    assert!(app.current.view.y > 0, "{}", app.status_text());
    key(&mut app, "C-x");
    assert!(!app.status_text().contains("queue full"));
    drain(&mut app);
}

#[test]
fn during_task_burst_joins_the_tail_and_leaves_room_for_blur() {
    let mut app = page(
        r#"<input id=q><input id=r><p id=t>.</p><script>
        const t=document.getElementById('t');
        let n=0;
        document.addEventListener('input',()=>n++);
        document.addEventListener('change',e=>t.textContent=n+":"+e.target.value);
    </script>"#,
    );
    key(&mut app, "Tab");
    for _ in 0..36 {
        app.input(Input::Paste("a"), &mut Board::default());
    }
    assert!(app.status_text().contains("combined"));
    key(&mut app, "Tab");
    app.input(Input::Paste("b"), &mut Board::default());
    assert!(app.status_text().contains("queue full"));
    assert_eq!(app.current.field.as_ref().unwrap().entry.text(), "");
    drain(&mut app);
    assert!(
        page_text(&app).contains(&format!("33:{}", "a".repeat(36))),
        "{}",
        page_text(&app)
    );
    assert!(app.current.doc.script.as_ref().unwrap().running());
    app.input(Input::Paste("b"), &mut Board::default());
    drain(&mut app);
    assert_eq!(app.current.forms.typed(by_id(&app, "r")), Some("b"));
}

#[test]
fn during_task_earlier_changes_are_kept_across_fields_and_a_wheel_turn() {
    let mut app = page(
        r#"<input id=a><input id=b><input id=c><p id=t>.</p><script>
        const t=document.getElementById('t');
        document.addEventListener('input',e=>t.textContent+='+'+e.target.value);
        document.addEventListener('change',e=>t.textContent+='!'+e.target.value);
    </script>"#,
    );
    for text in ["x", "y", "z"] {
        key(&mut app, "Tab");
        app.input(Input::Paste(text), &mut Board::default());
    }
    app.input(
        Input::Wheel {
            rows: 1,
            columns: 0,
        },
        &mut Board::default(),
    );
    key(&mut app, "a");
    drain(&mut app);
    assert!(
        page_text(&app).contains(".+x!x+y!y+z+za"),
        "{}",
        page_text(&app)
    );
}

#[test]
fn during_task_paste_outlives_keydown_without_a_stale_default() {
    use td_page::controls::{Public, State};
    let mut app = page(
        r#"<input id=q><p id=t>.</p><script>
        const t=document.getElementById('t'), q=document.getElementById('q');
        q.addEventListener('keydown',e=>{t.textContent+=e.key;q.value="old";});
        q.addEventListener('input',()=>t.textContent+='='+q.value);
    </script>"#,
    );
    key(&mut app, "Tab");
    key(&mut app, "x");
    app.input(Input::Paste("paste"), &mut Board::default());
    drain(&mut app);
    let q = by_id(&app, "q");
    assert_eq!(app.current.forms.typed(q), Some("paste"));
    assert_eq!(laid(&app).tree().public(q), Some(Public::Text("paste")));
    assert_eq!(app.current.field.as_ref().unwrap().entry.text(), "paste");
    assert!(page_text(&app).contains(".x=paste"), "{}", page_text(&app));
    assert!(app.current.doc.script.as_ref().unwrap().running());
}

#[test]
fn during_task_an_old_publication_cannot_undo_newer_edits_or_leak_private_ones() {
    use td_page::controls::{Public, State};
    let mut app = page(
        r#"<input id=q><input type=password id=p><p id=t>.</p><script>
        const t=document.getElementById('t'), q=document.getElementById('q');
        document.addEventListener("input",e=>{t.textContent+="["+e.target.value+"]";if(q.value==="a")q.value="stale";});
        document.addEventListener("change",e=>t.textContent+="!"+e.target.value);
    </script>"#,
    );
    key(&mut app, "Tab");
    for value in ["a", "b", "c"] {
        app.input(Input::Paste(value), &mut Board::default());
    }
    let q = by_id(&app, "q");
    drained(&app.renderer);
    app.poll(0);
    assert_eq!(app.current.field.as_ref().unwrap().entry.text(), "abc");
    assert_eq!(app.current.forms.typed(q), Some("abc"));
    key(&mut app, "Tab");
    app.input(Input::Paste("private"), &mut Board::default());
    drain(&mut app);
    assert_eq!(app.current.forms.typed(by_id(&app, "p")), Some("private"));
    assert_eq!(laid(&app).tree().public(q), Some(Public::Text("abc")));
    let text = page_text(&app);
    assert!(
        text.contains(".[a][ab][abc]!abc") && !text.contains("private"),
        "{text}"
    );
    assert!(app.current.doc.script.as_ref().unwrap().running());
}

#[test]
fn during_task_click_superseded_by_wheel_key_or_press_keeps_the_handler() {
    for action in ["wheel", "key", "press"] {
        let mut app = page(
            r#"<body style='height:3000px'><a href=/lost>link</a><p id=t>.</p><script>
            const t=document.getElementById('t');
            document.addEventListener("click",e=>{t.textContent+="c";if(t.textContent.length>2)e.preventDefault()});
            document.addEventListener("keydown",e=>t.textContent+=e.key);
        </script>"#,
        );
        let at = point(&app, 0, 1);
        app.click_at(at, 5000);
        assert!(app.current.task.is_some());
        let expected = match action {
            "wheel" => {
                app.input(
                    Input::Wheel {
                        rows: 1,
                        columns: 0,
                    },
                    &mut Board::default(),
                );
                assert!(app.current.view.y > 0);
                ".c"
            }
            "key" => {
                key(&mut app, "a");
                ".ca"
            }
            _ => {
                app.click_at(at, 6000);
                ".cc"
            }
        };
        drain(&mut app);
        assert!(app.loading.is_none());
        assert!(
            app.current.doc.script.as_ref().unwrap().running(),
            "{action}"
        );
        assert!(
            page_text(&app).contains(expected),
            "{action}: {}",
            page_text(&app)
        );
    }
}

#[test]
fn during_task_detached_control_drops_the_edit_without_retargeting() {
    let mut app = page(
        r#"<input id=q><p id=t>.</p><script>
        const t=document.getElementById("t"),q=document.getElementById("q");
        q.addEventListener("keydown",()=>{q.remove();t.textContent="safe";});
        document.addEventListener("input",()=>t.textContent="wrong");
    </script>"#,
    );
    key(&mut app, "Tab");
    key(&mut app, "x");
    app.input(Input::Paste("visible"), &mut Board::default());
    drain(&mut app);
    assert!(app.current.doc.script.as_ref().unwrap().running());
    assert_eq!(page_text(&app).trim(), "safe");
}

#[test]
fn reset_cancellation_preserves_both_private_and_public_values() {
    use td_page::controls::{Public, State};
    let mut app = page(
        r#"<form id=f><input id=p type=password><input type=reset><input id=q value=q></form>
        <script>document.getElementById('q').value='Q';</script>"#,
    );
    let p = by_id(&app, "p");
    let q = by_id(&app, "q");
    for chord in ["Tab", "x", "Tab", "space"] {
        key(&mut app, chord);
    }
    assert!(app.current.task.is_some());
    assert_eq!(app.current.forms.typed(p), Some("x"));
    let form = by_id(&app, "f");
    app.reset_form(form);
    assert!(app.status_text().contains("busy"));
    key(&mut app, "Escape");
    drain(&mut app);
    app.reset_form(form);
    assert!(app.status_text().contains("stopped"));
    assert_eq!(app.current.forms.typed(p), Some("x"));
    assert_eq!(laid(&app).tree().public(q), Some(Public::Text("Q")));
}

#[test]
fn submit_after_tab_waits_for_the_change_handler_before_another_gesture() {
    let mut app = page(
        r#"<form><input id=q><input type=submit></form>
        <script>document.addEventListener('change',e=>e.target.value='changed');</script>"#,
    );
    for k in ["Tab", "a"] {
        key(&mut app, k);
    }
    drain(&mut app);
    key(&mut app, "Tab");
    key(&mut app, "space");
    assert!(app.status_text().contains("press Space again"));
    key(&mut app, "Return");
    assert!(app.status_text().contains("press Enter again"));
    assert!(app.loading.is_none());
    drain(&mut app);
    assert_eq!(
        laid(&app).tree().public(by_id(&app, "q")),
        Some(td_page::controls::Public::Text("changed"))
    );
}

#[test]
fn reset_survives_repeated_keys_pending_tab_and_wheel() {
    use td_page::controls::{Public, State};
    let mut app = page(
        r#"<form><input id=p type=password><input type=reset><input id=q value=q></form>
        <script>document.getElementById('q').value='Q';</script>"#,
    );
    let p = by_id(&app, "p");
    let q = by_id(&app, "q");
    for k in ["Tab", "x", "Tab", "space", "space"] {
        key(&mut app, k);
    }
    assert!(app.status_text().contains("busy"));
    assert!(app.current.task.is_some());
    key(&mut app, "S-Tab");
    assert!(app.current.field.is_none());
    app.input(
        Input::Wheel {
            rows: 1,
            columns: 0,
        },
        &mut Board::default(),
    );
    drain(&mut app);
    assert_eq!(app.current.forms.typed(p), None);
    assert_eq!(laid(&app).tree().public(q), Some(Public::Text("q")));
    assert!(app.current.doc.script.as_ref().unwrap().running());
}

#[test]
fn reverting_click_does_not_commit_on_editor_blur() {
    let mut app = page(
        r#"<input id=q value=base><p id=t>.</p>
        <script>
        document.addEventListener('click',e=>e.target.value='base');
        document.addEventListener('change',()=>document.getElementById('t').textContent='wrong');
        </script>"#,
    );
    key(&mut app, "Tab");
    key(&mut app, "a");
    drain(&mut app);
    app.click_at(on_control(&app, by_id(&app, "q")), 5000);
    drain(&mut app);
    assert!(!page_text(&app).contains("wrong"));
    assert!(app.current.field.is_none());
}

#[test]
fn copied_fields_never_submit_the_persons_private_edits() {
    use td_page::controls::{form_entries, State, Value};
    let mut app = page(
        r#"<section><input id=p type=password name=p><input name=q autocomplete=one-time-code id=q><textarea name=t id=t></textarea></section>
    <button type=button id=b>Copy</button><form id=f></form><p id=status>waiting</p>
    <script>
    document.querySelector("button").addEventListener("click",()=>{
        const block=document.querySelector("section"),f=document.querySelector("form");
        f.append(block.cloneNode(true),document.importNode(block,true));
        document.querySelector("p").textContent="copied";
    });
    </script>"#,
    );
    for (id, text) in [("p", "pass"), ("q", "secret"), ("t", "memo")] {
        key(&mut app, "Tab");
        drain(&mut app);
        app.input(Input::Paste(text), &mut Board::default());
        drain(&mut app);
        assert_eq!(app.current.forms.typed(by_id(&app, id)), Some(text));
    }
    let point = on_control(&app, by_id(&app, "b"));
    app.click_at(point, 5000);
    drain(&mut app);
    assert!(page_text(&app).contains("copied"));
    let mut names = String::new();
    let entries = form_entries(
        laid(&app).tree(),
        by_id(&app, "f"),
        None,
        &app.current.forms,
        &mut |name, value| {
            names.extend(name);
            let Value::Text(text) = value else {
                panic!("expected a text field")
            };
            assert!(text.next().is_none());
            Ok::<(), ()>(())
        },
    )
    .unwrap();
    assert_eq!(names, "pqtpqt");
    assert!(!entries.password);
}
