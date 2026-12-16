use super::*;

fn click_button(app: &mut App) {
    app.click_at(on_control(app, by_id(app, "b")), 5000);
    wait(app, |app| app.current.task.is_none());
    settle(app);
    relaid(app);
}

#[test]
fn a_shadow_form_cannot_request_an_empty_navigation() {
    let (mut app, table) = visit(
        true,
        200,
        HTML,
        r#"<p>click</p><div id=h></div><form id=f action=/result><input name=q></form>
        <script>
        const root=document.getElementById('h').attachShadow({mode:'open'});
        const f=document.getElementById('f');
        root.appendChild(f);
        document.addEventListener('click',()=>f.requestSubmit());
        </script>"#,
    );
    assert!(laid(&app)
        .tree()
        .document()
        .in_shadow_tree(by_id(&app, "f")));
    dispatch(&mut app);
    assert_eq!(table.urls(), [HERE]);
}

#[test]
fn mixed_post_reports_only_the_uncanceled_public_field() {
    let (mut app, table) = visit(
        true,
        200,
        HTML,
        r#"<form action=/result method=post>
        <input type=password><input required id=a><input required id=q>
        <button id=b>send</button></form><script>
        document.getElementById('a').oninvalid=e=>e.preventDefault();
        </script>"#,
    );
    click_button(&mut app);
    assert_eq!(app.focused(), Some(by_id(&app, "q")));
    assert!(app.status_text().contains("not sent"));
    assert_eq!(table.urls(), [HERE]);
}

#[test]
fn failed_explicit_requests_leave_the_default_submission_in_place() {
    let next = "https://example.org/result?q=changed";
    let markup = r#"<form id=f action=/result><input id=q name=q value=before><button id=b>send</button></form>
        <form id=other><input required></form><script>
        document.getElementById('b').onclick=()=>document.getElementById('other').requestSubmit();
        document.getElementById('f').onsubmit=()=>{document.getElementById('q').value='changed'};
        </script>"#;
    let table = Arc::new(
        site()
            .page(HERE, "text/html", markup)
            .page(next, "text/html", "sent"),
    );
    let mut app = app_over(table.clone());
    app.script = true;
    app.open(HERE);
    settle(&mut app);
    relaid(&mut app);
    click_button(&mut app);
    assert_eq!(table.urls(), [HERE, next]);
}

#[test]
fn ordinary_submit_click_keeps_cancellation_and_native_required_feedback() {
    for (required, want) in [("required", "invalid"), ("", "canceled")] {
        let markup = format!(
            r#"<form id=f action=/result><input id=q name=q {required}><button id=b>send</button></form>
        <script>
        const q=document.getElementById('q');
        q.oninvalid=()=>{{}};
        q.form.onsubmit=e=>{{if(e.submitter.id==="b")e.preventDefault()}};
        </script>"#
        );
        let (mut app, table) = visit(true, 200, HTML, &markup);
        click_button(&mut app);
        assert_eq!(table.urls(), [HERE], "{want}");
        assert_eq!(app.focused() == Some(by_id(&app, "q")), want == "invalid");
    }
}

#[test]
fn submitter_must_still_be_enabled_and_permitted() {
    for attr in [
        "disabled",
        "formmethod=post",
        "formtarget=_blank",
        "formaction=//elsewhere.test/x",
        "formaction=http://example.org/x",
    ] {
        let markup = format!(
            r#"<p>click</p><form id=f action=/result><button id=b {attr}>go</button></form>
        <script>
        const f=document.getElementById('f'),b=document.getElementById('b');
        document.onclick=()=>f.requestSubmit(b);
        </script>"#
        );
        let (mut app, table) = visit(true, 200, HTML, &markup);
        dispatch(&mut app);
        assert_eq!(table.urls(), [HERE], "{attr}");
        assert!(!app.prompted());
    }
}

#[test]
fn a_click_can_request_a_public_same_origin_get_after_validation() {
    let next = "https://example.org/result?q=live+answer&checked=yes&go=now";
    let markup = r#"<p>click</p><form id=f action=/result>
        <input id=q name=q required><input type=checkbox name=checked id=c value=yes>
        <button name=go value=now id=b>submit</button></form>
        <script>
        const f=document.getElementById('f'),b=document.getElementById('b');
        f.onsubmit=e=>{
            if(e.submitter!==b || !e.cancelable || !e.bubbles)e.preventDefault();
            document.getElementById('q').value='live answer';
            document.getElementById('c').checked=true;
        };
        document.addEventListener('click',e=>{
            e.preventDefault();
            document.getElementById('q').value='before';
            f.requestSubmit(b);
        });
        </script>"#;
    let table = Arc::new(site().page(HERE, "text/html", markup).page(
        next,
        "text/html",
        "<p>accepted",
    ));
    for button in [false, true] {
        let mut app = app_over(table.clone());
        app.script = true;
        app.open(HERE);
        settle(&mut app);
        relaid(&mut app);
        if button {
            click_button(&mut app)
        } else {
            dispatch(&mut app)
        }
        assert_eq!(page_text(&app).trim(), "accepted", "button={button}");
    }
    assert_eq!(table.urls(), [HERE, next, HERE, next]);
}

#[test]
fn request_submit_is_not_a_private_or_background_navigation() {
    for (attr, control, handler) in [
        (
            "action=/result",
            "<input type=password name=p value=secret>",
            "",
        ),
        ("action=/result", "<input type=file name=src>", ""),
        (
            "action=/result",
            "<input autocomplete=email name=a value=secret>",
            "",
        ),
        ("action=/result", "<textarea name=t>private</textarea>", ""),
        (
            "action=/result",
            "<input type=hidden name=t value=private>",
            "",
        ),
        ("action=/result", "<input type=checkbox required>", ""),
        ("action=/result", "<input id=t required>", ""),
        ("action=/result", "<input name=t>", "e.preventDefault()"),
        ("action=/result", "<input name=t>", "f.remove()"),
        (
            "action=/result",
            "<input name=t>",
            "document.getElementById('p').remove()",
        ),
        ("action=/result method=post", "", ""),
        ("action=https://elsewhere.test/request", "", ""),
        ("action=http://example.org/request", "", ""),
        ("action=/result target=_blank", "", ""),
    ] {
        let markup = format!(
            r#"<p id=p>click</p><form id=f {attr}>{control}</form>
        <script>
        const f=document.getElementById('f');
        f.onsubmit=e=>{{{handler}}};
        document.addEventListener('click',e=>{{e.preventDefault();f.requestSubmit()}});
        </script>"#
        );
        let (mut app, table) = visit(true, 200, HTML, &markup);
        dispatch(&mut app);
        assert_eq!(table.urls(), [HERE], "{markup}");
        assert!(!app.prompted());
        assert!(
            app.current.doc.script.as_ref().is_some_and(|s| s.running()),
            "{markup}"
        );
    }
    let (mut app, table) = visit(
        true,
        200,
        HTML,
        r#"<p id=t>click</p><form id=f action=/result></form>
        <script>
        const f=document.getElementById('f');
        f.requestSubmit();
        setTimeout(()=>{f.requestSubmit();document.getElementById('t').textContent='timer'},0)
        </script>"#,
    );
    await_text(&mut app, "timer");
    dispatch(&mut app);
    assert_eq!(table.urls(), [HERE]);
}
