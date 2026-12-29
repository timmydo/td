//! Scripted raster images share the ordinary browser fetch path.
use super::*;

const FOREIGN: &str = "https://cdn.example.org/a.png";

fn drain(app: &mut App) {
    let deadline = Instant::now() + WAIT;
    loop {
        // dispatch holds the test clock. Separate replies can need
        // separate layout passes, throttled by PICTURE_SETTLE.
        if app.clock.fixed.is_some() {
            tick(app, pictures::PICTURE_SETTLE);
        }
        app.poll(0);
        if app.current.task.is_none()
            && app.current.relayout.is_none()
            && !app.current.again
            && !app.current.pictures.as_ref().is_some_and(Pictures::busy)
            && app.timer_wait().is_none()
        {
            return;
        }
        assert!(Instant::now() < deadline, "picture handlers did not finish");
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn a_later_picture_uses_its_chosen_candidate_and_reports_the_result_once() {
    let page = r#"<p id=t>.</p><script>
        const t=document.getElementById("t");
        document.addEventListener("click",()=>{
            const img=document.createElement("img");
            img.onload=e=>{ t.textContent+=e.type+":"+e.target.id; img.removeAttribute("srcset"); };
            img.onerror=()=>t.textContent+="!";
            img.id="x"; img.src="/missing"; img.srcset="/one.png 1x";
            document.body.appendChild(img);
        });
        </script>"#;
    let (mut app, table) = load(replies(site().page(HERE, "text/html", page)));
    assert_eq!(table.urls(), [HERE]);
    dispatch(&mut app);
    drain(&mut app);
    assert_eq!(table.urls(), [HERE, ONE, "https://example.org/missing"]);
    assert_eq!(page_text(&app).trim(), ".load:x!");
    assert!(table.reach().iter().skip(1).all(|(_, public)| *public));
}

#[test]
fn a_policy_or_filter_refusal_reports_error_without_a_request_or_activation() {
    let page = r#"<p id=t>.</p><form action="/should-not-send"></form><script>
        document.addEventListener("click",()=>{
            const img=document.createElement("img");
            img.onerror=e=>{
                document.getElementById("t").textContent=e.type;
                document.querySelector("form").submit();
            };
            img.src="/one.png";document.body.appendChild(img);
        });
        </script>"#;
    for policy in ["img-src 'none'", "img-src 'self'"] {
        let table = Arc::new(replies(site().reply(
            HERE,
            200,
            &[HTML[0], ("content-security-policy", policy)],
            page.as_bytes(),
        )));
        let mut app = if policy == "img-src 'none'" {
            app_over(table.clone())
        } else {
            blocking_app(&table, "||example.org/one.png$image\n")
        };
        app.script = true;
        app.open(HERE);
        settle(&mut app);
        relaid(&mut app);
        dispatch(&mut app);
        drain(&mut app);
        assert_eq!(table.urls(), [HERE]);
        assert_eq!(page_text(&app).trim(), "error", "{policy}");
        assert!(app.current.pending.is_none());
        assert!(app.loading.is_none());
    }
}

#[test]
fn a_foreign_answer_or_error_is_never_an_image_event_even_after_returning_home() {
    for (target, bounce) in [(FOREIGN, false), ("/start", false), ("/start", true)] {
        let page = format!(
            r#"<p id=t>.</p><script>
            const img=document.createElement("img");
            img.onload=img.onerror=e=>document.getElementById("t").textContent+=e.type;
            img.src="{target}"; document.body.appendChild(img);
            </script>"#
        );
        let table = replies(
            site()
                .reply(
                    HERE,
                    200,
                    &[HTML[0], ("set-cookie", "mine=1; Secure")],
                    page.as_bytes(),
                )
                .redirect("https://example.org/start", FOREIGN),
        );
        let table = if bounce {
            table.redirect(FOREIGN, ONE)
        } else if target == FOREIGN {
            table.reply(FOREIGN, 200, PNG, &png(24, 16, [0, 1, 2]))
        } else {
            table
        };
        let (mut app, table) = load(table);
        drain(&mut app);
        assert!(table.urls().iter().any(|s| s == FOREIGN));
        assert_eq!(fits(&app).len(), usize::from(target == FOREIGN || bounce));
        assert!(table
            .sent()
            .iter()
            .filter(|(url, _)| url == FOREIGN || url == ONE)
            .all(|(_, cookie)| cookie.is_empty()));
        assert_eq!(page_text(&app).trim(), ".");
    }
}

#[test]
fn a_new_image_does_not_replay_an_unchanged_ones_load_handler() {
    let html = r#"<p id=t>.</p><img id=x src="/one.png"><script>
        const t=document.getElementById("t");
        document.getElementById("x").onload=()=>{
            t.textContent+="a";
            if (t.textContent!==".a") return;
            const img=document.createElement("img");
            img.onload=()=>t.textContent+="b";
            img.src="/two.png";
            document.body.appendChild(img);
        };
        </script>"#;
    let (mut app, table) = load(replies(site().page(HERE, "text/html", html)));
    drain(&mut app);
    assert_eq!(table.urls(), [HERE, ONE, TWO]);
    assert_eq!(page_text(&app).trim(), ".ab");
    assert_eq!(fits(&app).len(), 2);
}

#[test]
fn an_unchanged_fetch_survives_a_sibling_edit_without_a_duplicate() {
    let html = r#"<p id=t>go</p><img id=x src="/one.png"><script>
        const t=document.getElementById("t");
        document.getElementById("x").onload=()=>t.textContent+="x";
        document.addEventListener("click",()=>{
            const y=document.createElement("img");
            y.onload=()=>t.textContent+="y";
            y.src="/two.png";
            document.body.appendChild(y);
        });
        </script>"#;
    let (gate, release) = gate(replies(site().page(HERE, "text/html", html)), &[ONE]);
    let mut app = app_over(gate.clone());
    app.script = true;
    app.open(HERE);
    settle(&mut app);
    asked(&mut app, &gate, ONE);
    dispatch(&mut app);
    // The later image is displayed while the original is still in flight.
    wait(&mut app, |app| page_text(app).contains('y'));
    release.send(()).unwrap();
    drop(release);
    drain(&mut app);
    assert_eq!(started(&gate), [HERE, ONE, TWO]);
    assert_eq!(page_text(&app).matches('x').count(), 1);
    assert_eq!(page_text(&app).matches('y').count(), 1);
}

#[test]
fn changing_the_source_suppresses_a_late_answer_even_with_the_same_node() {
    let html = r#"<p id=t>go</p><img id=x src="/one.png"><script>
        const t=document.getElementById("t"),x=document.getElementById("x");
        x.onload=()=>t.textContent+="*"; x.onerror=()=>t.textContent+="!";
        document.addEventListener("click",()=>{x.src="/two.png"});
        </script>"#;
    let (gate, release) = gate(replies(site().page(HERE, "text/html", html)), &[ONE]);
    let mut app = app_over(gate.clone());
    app.script = true;
    app.open(HERE);
    settle(&mut app);
    asked(&mut app, &gate, ONE);
    dispatch(&mut app);
    release.send(()).unwrap();
    drain(&mut app);
    slots_free(&app);
    drain(&mut app);
    assert_eq!(started(&gate), [HERE, ONE, TWO]);
    assert_eq!(page_text(&app).trim(), "go*");
    assert_eq!(fits(&app), [(picture_nodes(&app)[0], 48, 21)]);
}

#[test]
fn escape_stops_the_script_while_waiting_for_an_image_handler() {
    let html = r#"<p id=t>go</p><img id=x src="/one.png"><script>
        const x=document.getElementById("x");
        x.onload=x.onerror=()=>{ x.src="/two.png" };
        </script>"#;
    let (gate, release) = gate(replies(site().page(HERE, "text/html", html)), &[ONE]);
    let mut app = app_over(gate.clone());
    app.script = true;
    app.open(HERE);
    settle(&mut app);
    asked(&mut app, &gate, ONE);
    assert!(app.stop());
    assert!(!app.current.doc.script.as_ref().unwrap().running());
    drop(release);
    slots_free(&app);
    drain(&mut app);
    assert_eq!(started(&gate), [HERE, ONE]);
}

#[test]
fn the_picture_slots_refill_after_sixty_four_requests() {
    let html = r#"<p id=t>.</p><script>
        const t=document.getElementById("t"),x=document.createElement("img");
        let n=0;
        x.onload=()=>{
            n++; t.textContent=String(n);
            if(n<66) x.src=n%2?"/two.png":"/one.png";
        };
        x.src="/one.png";document.body.appendChild(x);
        </script>"#;
    let (mut app, table) = load(replies(site().page(HERE, "text/html", html)));
    drain(&mut app);
    assert_eq!(table.urls().len(), 67);
    assert_eq!(page_text(&app).trim(), "66");
    assert_eq!(fits(&app).len(), 1);
    assert_eq!(app.slots.out(), 0);
}

#[test]
fn a_script_can_associate_public_fields_with_its_new_form_only() {
    let page = r#"<p>go</p><form id=old><input name=q id=q value=public>
        <input type=password id=p name=p value=private><button id=b>go</button></form>
        <script>
        const f=document.createElement("form"), q=document.getElementById("q"),
            b=document.getElementById("b"), p=document.getElementById("p");
        f.id="new";document.body.appendChild(f);
        const list=f.elements;
        q.setAttribute("form","new"); b.setAttribute("form","new");
        try { p.setAttribute("form","new") } catch(_) {}
        document.addEventListener("click", e=>{
            e.preventDefault();
            if(list.length===2 && p.getAttribute("form")===null && !p.value)
                f.requestSubmit(b);
        });
        </script>"#;
    let next = "https://example.org/script?q=public";
    for (policy, allowed) in [("form-action 'self'", true), ("form-action 'none'", false)] {
        let table = Arc::new(
            site()
                .reply(
                    HERE,
                    200,
                    &[HTML[0], ("content-security-policy", policy)],
                    page.as_bytes(),
                )
                .page(next, "text/html", "sent"),
        );
        let mut app = app_over(table.clone());
        app.script = true;
        app.open(HERE);
        settle(&mut app);
        relaid(&mut app);
        assert_eq!(table.urls(), [HERE]);
        dispatch(&mut app);
        if allowed {
            assert_eq!(table.urls(), [HERE, next]);
        } else {
            assert_eq!(table.urls(), [HERE]);
            assert!(app
                .message
                .as_deref()
                .is_some_and(|s| s.contains("content security policy")));
        }
    }
}
