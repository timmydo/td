use super::*;

#[test]
fn chosen_files_do_not_follow_controls_to_another_form() {
    let (mut app, _) = visit(
        true,
        200,
        HTML,
        r#"
        <p>Move</p><form id=f><input type=file name=up id=up></form>
        <form id=g></form>
        <script>
        document.addEventListener('click',()=>{
            document.getElementById('g').appendChild(document.getElementById('up'));
        });
        </script>"#,
    );
    let id = by_id(&app, "up");
    app.picker = Chooser::answering(vec![Answer::Files(vec![(
        "private.txt",
        b"private".to_vec(),
    )])]);
    app.choose_files(id);
    picked(&mut app);
    assert!(app.current.forms.file(id, 0).is_some());
    dispatch(&mut app);
    assert_eq!(
        td_page::controls::form_owner(laid(&app).tree(), id),
        Some(by_id(&app, "g"))
    );
    assert!(app.current.forms.file(id, 0).is_none());
}

#[test]
fn chosen_files_stay_out_of_script_formdata_and_wait_for_the_person() {
    let (mut app, table) = visit(
        true,
        200,
        HTML,
        r#"
        <p>Inspect</p><form id=f method=post action=/upload enctype=multipart/form-data>
        <input type=password name=secret value=private>
        <input type=file name=selected id=up></form>
        <script>
        document.addEventListener("click",()=>{
            const f=document.querySelector("form");
            const fields=new FormData(f);
            const file=fields.get("selected");
            document.title=file.name+"/"+file.size+"/"+fields.has("secret");
            f.requestSubmit();
        });
        </script>"#,
    );
    app.picker = Chooser::answering(vec![Answer::Files(vec![(
        "secret.txt",
        b"private file".to_vec(),
    )])]);
    let id = by_id(&app, "up");
    app.choose_files(id);
    picked(&mut app);
    assert_eq!(app.current.forms.file(id, 0).unwrap().name, "secret.txt");
    dispatch(&mut app);
    assert_eq!(app.current.doc.title.as_deref(), Some("/0/false"));
    assert!(!app.prompted());
    assert_eq!(table.urls(), [HERE]);
    app.submit_form(by_id(&app, "f"), None);
    assert!(app.prompted() && app.loading.is_none());
    key(&mut app, "Escape");
    assert_eq!(table.urls(), [HERE]);
}

#[test]
fn during_task_passkey_does_not_exempt_a_queued_link_from_revalidation() {
    let (mut app, table) = visit(
        true,
        200,
        &[
            ("content-type", "text/html"),
            (
                "content-security-policy",
                "base-uri 'none'; form-action 'self'",
            ),
        ],
        r#"<a href="/before" id=a>link</a>
        <form method=post action="/" data-challenge="AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=">
        <input type=hidden name=passkey><button type=button id=b>Go</button></form>
        <p id=t>.</p><script>
        const t=document.getElementById("t"), a=document.getElementById("a");
        a.onclick=()=>{t.textContent+="clicked"};
        document.getElementById("b").addEventListener("click", async () => {
            a.href="/after";
            try {
                const challenge = new Uint8Array(32);
                await navigator.credentials.get({publicKey:{challenge,rpId:location.hostname,
                      userVerification:"required",timeout:120000}});
            } catch {t.textContent+="denied"}
        });</script>"#,
    );
    let link = point(&app, 0, 1);
    app.click_at(on_control(&app, by_id(&app, "b")), 5000);
    app.click_at(link, 6000);
    wait(&mut app, |app| app.current.task.is_none());
    assert!(app.loading.is_none());
    assert_eq!(table.urls(), [HERE]);
    assert!(app.passkey.is_none());
    assert!(
        page_text(&app).contains(".deniedclicked"),
        "{}",
        page_text(&app)
    );
}

#[test]
fn during_task_a_later_press_cannot_authorize_an_earlier_passkey_request() {
    let (mut app, table) = visit(
        true,
        200,
        &[
            ("content-type", "text/html"),
            (
                "content-security-policy",
                "base-uri 'none'; form-action 'self'",
            ),
        ],
        r#"<form method=post action="/" data-challenge="AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=">
        <input type=hidden name=passkey><button type=button id=b>Go</button></form>
        <p id=t>.</p><script>
        const t=document.getElementById("t");
        document.getElementById("b").addEventListener("click", async () => {
            if(t.textContent!=="."){t.textContent+="again";return}
            t.textContent+="start";
            try {
                const challenge = new Uint8Array(32);
                await navigator.credentials.get({publicKey:{challenge,rpId:location.hostname,
                      userVerification:"required",timeout:120000}});
            } catch {t.textContent+="denied"}
        });</script>"#,
    );
    let at = on_control(&app, by_id(&app, "b"));
    app.click_at(at, 5000);
    app.click_at(at, 6000);
    wait(&mut app, |app| app.current.task.is_none());
    relaid(&mut app);
    assert!(app.passkey.is_none());
    assert!(table.posts.lock().unwrap().is_empty());
    assert!(
        page_text(&app).contains(".startdeniedagain"),
        "{}",
        page_text(&app)
    );
}

#[test]
fn passkey_script_returns_only_the_prompt_answer_to_the_live_form() {
    let script = r#"
const f = document.querySelector("form"), b = f.querySelector("button");
const bytes = s => Uint8Array.from(atob(s), c => c.charCodeAt(0));
const encode = d => btoa(String.fromCharCode(...new Uint8Array(d))).replace(/\+/g,"-").replace(/\//g,"_").replace(/=+$/,"");
b.addEventListener("click", async () => {
  b.disabled = true;
  try {
    const challenge = bytes(f.dataset.challenge), id = location.hostname;
    const userVerification = "required", timeout = 120000;
    const c = f.dataset.handle
      ? await navigator.credentials.create({publicKey:{challenge,timeout,rp:{id,name:"td-forge"},
          user:{id:bytes(f.dataset.handle),name:"Integrator",displayName:"Integrator"},
          authenticatorSelection:{residentKey:"required",requireResidentKey:true,userVerification},
          pubKeyCredParams:[{type:"public-key",alg:-7}],attestation:"none"}})
      : await navigator.credentials.get({publicKey:{challenge,rpId:id,userVerification,timeout}});
    const r = c.response;
    const fields = f.dataset.handle ? [r.clientDataJSON,r.getAuthenticatorData()]
      : [r.clientDataJSON,r.authenticatorData,c.rawId,r.userHandle,r.signature];
    f.querySelector("input").value = fields.map(encode).join(".");
    f.submit();
  } catch {
    b.disabled = false;
    document.getElementById("status").textContent="unavailable";
  }
});"#;
    let challenge = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
    for handle in ["", challenge] {
        let html = format!(
            r#"<form method=post action="/" id=passkey data-challenge="{challenge}" data-handle="{handle}">
        <input type=hidden name=passkey><button type=button id=b>Go</button></form>
        <input id=other><p id=status></p><script>{script}</script>"#
        );
        let (mut app, table) = visit(
            true,
            200,
            &[
                ("content-type", "text/html"),
                (
                    "content-security-policy",
                    "base-uri 'none'; form-action 'self'",
                ),
            ],
            &html,
        );
        click_button(&mut app);
        assert!(app.passkey.is_some(), "{}", page_text(&app));
        assert!(table.posts.lock().unwrap().is_empty());
        key(&mut app, "Return");
        assert!(app.passkey.is_some());
        let _ = window_pixels(&mut app);
        assert!(app.passkey.is_some());
        let (links, window) = mpsc::sync_channel(1);
        app.links = Some(window);
        links.send(format!("{HERE}#passkey")).unwrap();
        app.poll(0);
        assert!(app.passkey.is_some());
        assert!(links.try_send(String::new()).is_err());
        app.links = None;
        app.driven = true;
        key(&mut app, "Escape");
        assert!(app.passkey.is_some());
        app.driven = false;
        let (cancel, pin, _reply) = app.passkey.as_mut().unwrap().simulate_pin();
        key(&mut app, "1");
        let _ = window_pixels(&mut app);
        for chord in ["2", "3", "5", "Backspace", "4", "Return"] {
            key(&mut app, chord);
        }
        assert!(pin.try_recv().is_err());
        key(&mut app, "5");
        key(&mut app, "Return");
        assert!(pin.try_recv().is_ok());
        app.input(Input::Focus(false), &mut Board::default());
        assert!(cancel.cancelled());
        assert!(app.passkey.is_none());
        assert!(table.posts.lock().unwrap().is_empty());
        app.input(Input::Focus(true), &mut Board::default());
        wait(&mut app, |app| app.current.task.is_none());
        relaid(&mut app);
        click_button(&mut app);
        assert!(app.passkey.is_some());
        if handle.is_empty() {
            key(&mut app, "Escape");
        } else {
            app.passkey.as_mut().unwrap().expire();
            app.key_poll();
        }
        wait(&mut app, |app| app.current.task.is_none());
        relaid(&mut app);
        assert!(
            page_text(&app).contains("unavailable"),
            "{}",
            page_text(&app)
        );
        assert!(table.posts.lock().unwrap().is_empty());
        click_button(&mut app);
        let mut data = [0; 1024];
        let mut out = data.as_mut_slice();
        let (user, sig): (&[u8], &[u8]) = if handle.is_empty() {
            (b"user", b"sig")
        } else {
            (b"", b"")
        };
        for part in [b"auth".as_slice(), b"key", user, sig] {
            out.write_all(&(part.len() as u16).to_be_bytes()).unwrap();
            out.write_all(part).unwrap();
        }
        let answer = app
            .passkey
            .as_ref()
            .unwrap()
            .answer(data, &app.window_budget)
            .unwrap();
        let client = std::str::from_utf8(answer.fields().unwrap().client).unwrap();
        let op = if handle.is_empty() { "get" } else { "create" };
        assert_eq!(
            client,
            format!(
                r#"{{"type":"webauthn.{op}","challenge":"{}","origin":"https://example.org","crossOrigin":false}}"#,
                challenge.trim_end_matches('=')
            )
        );
        assert!(answer.matches(b"passkey=modified").is_none());
        app.finish_key_prompt(Some(answer));
        if handle.is_empty() {
            app.focus_control(by_id(&app, "other"));
            app.input(Input::Paste("unrelated"), &mut Board::default());
        }
        wait(&mut app, |app| app.current.task.is_none());
        settle(&mut app);
        let posts = table.posts.lock().unwrap();
        assert_eq!(posts.len(), 1, "{}", page_text(&app));
        assert_eq!(posts[0].0, "https://example.org/");
        let value = std::str::from_utf8(&posts[0].1).unwrap();
        assert!(value.starts_with("passkey="));
        assert!(value.ends_with(if handle.is_empty() {
            ".YXV0aA.a2V5.dXNlcg.c2ln"
        } else {
            ".YXV0aA"
        }));
        assert!(app.current.posted.as_ref().unwrap().body.is_none());
        drop(posts);
        key(&mut app, "C-r");
        assert!(
            app.status_text().contains("passkey"),
            "{}",
            app.status_text()
        );
        assert_eq!(table.posts.lock().unwrap().len(), 1);
    }
}

/// The compositor's close lets a waiting passkey prompt go and asks as it
/// does without one.
#[test]
fn a_close_at_a_passkey_prompt_asks_about_a_long_download() {
    let challenge = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
    let html = format!(
        r#"<form method=post action="/" id=passkey data-challenge="{challenge}" data-handle="">
        <input type=hidden name=passkey><button type=button id=b>Go</button></form><script>
        document.getElementById("b").addEventListener("click", async () => {{
          const challenge = Uint8Array.from(atob("{challenge}"), c => c.charCodeAt(0));
          try {{
            await navigator.credentials.get({{publicKey:{{challenge,rpId:location.hostname,
              userVerification:"required",timeout:120000}}}});
          }} catch {{}}
        }});</script>"#
    );
    let policy = "base-uri 'none'; form-action 'self'";
    let headers = [
        ("content-type", "text/html"),
        ("content-security-policy", policy),
    ];
    let (mut app, _) = visit(true, 200, &headers, &html);
    click_button(&mut app);
    assert!(app.passkey.is_some(), "{}", page_text(&app));
    let temp = home();
    let notes = "https://example.org/notes.txt";
    let (gate, release) = gate(downloads_site(), &[notes]);
    app.fetcher = gate.clone();
    app.home = Some(temp.to_path_buf());
    app.save_link(Url::parse(notes).unwrap(), crate::app::Chooser::Person);
    wait(&mut app, |_| out(&gate) == 1);
    let job = app.saving.iter().next().unwrap();
    let far = crate::app::saving::LONG + 1;
    job.state.written.store(far, Ordering::Release);
    app.input(Input::Close, &mut Board::default());
    assert!(!app.quit);
    assert!(app.passkey.is_none());
    let said = app.status_text().into_owned();
    assert!(said.contains("close again"), "{said}");
    app.input(Input::Close, &mut Board::default());
    assert!(app.quit);
    assert!(app.saving.iter().next().unwrap().state.cancel());
    release.send(()).unwrap();
    idle(&app);
}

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
        document.onclick=()=>{};
        setTimeout(()=>{f.requestSubmit();document.getElementById('t').textContent='timer'},0)
        </script>"#,
    );
    await_text(&mut app, "timer");
    dispatch(&mut app);
    assert_eq!(table.urls(), [HERE]);
}

#[test]
fn anchor_links_allowing_a_new_target_cannot_also_redirect_a_form() {
    for (before, change) in [
        (
            "",
            "e.preventDefault();document.querySelector('base').remove()",
        ),
        ("", "document.querySelector('base').remove()"),
        (
            "a.rel='noopener'",
            "document.querySelector('base').remove()",
        ),
        ("", "a.href='/b'"),
    ] {
        let markup = format!(
            r#"<base href="/sub/"><a href=/a>click</a>
        <form action=b><input name=q value=ok></form>
        <script>
            const a=document.querySelector('a'); {before};
            a.onclick=e=>{{
                {change};
                document.querySelector('form').requestSubmit();
            }};
        </script>"#
        );
        let (mut app, table) = script_link(&markup);
        dispatch(&mut app);
        assert_eq!(table.urls(), [HERE], "{before} {change}");
    }
}
