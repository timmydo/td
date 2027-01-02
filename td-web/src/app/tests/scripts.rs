use super::*;
mod canvas;
mod ui_events;

#[test]
fn script_builds_an_inline_svg_without_fetching_foreign_content() {
    let (mut app, table) = visit(
        true,
        200,
        HTML,
        r#"
    <body style="margin:0"><script>
    const ns="http://www.w3.org/2000/svg";
    const e=(name,attrs)=>{
        const el=document.createElementNS(ns,name);
        for(const k of Object.keys(attrs))el.setAttribute(k,attrs[k]);
        return el;
    };
    const svg=e("svg",{width:24,height:12,viewBox:"0 0 2 1",focusable:"false",display:"block"});
    svg.appendChild(e("div",{}));
    for(const name of ["title","desc"]){
        const label=e(name,{});
        label.appendChild(e("style",{}));
        svg.appendChild(label);
    }
    const shape=e("rect",{width:2,height:1,fill:"blue"});
    svg.appendChild(shape);
    const clip=e("clipPath",{id:"limit"});
    clip.appendChild(e("rect",{width:.5,height:1}));
    const defs=e("defs",{});
    defs.appendChild(clip);
    svg.appendChild(defs);
    const bars=e("g",{"clip-path":"url(#limit)",filter:"url(https://example.org/f.svg#f)"});
    bars.appendChild(e("rect",{width:2,height:1,fill:"yellow","clip-path":"url(https://example.org/c.svg#c)"}));
    svg.appendChild(bars);
    const group=e("_group",{});
    group.appendChild(e("rect",{width:2,height:1,fill:"yellow"}));
    svg.appendChild(group);
    svg.appendChild(e("RECT",{width:2,height:1,fill:"green"}));
    svg.appendChild(e("rect",{width:2,height:1,fill:"url(https://example.org/g.svg#g)"}));
    document.body.appendChild(svg);
    document.addEventListener("click",()=>shape.setAttribute("fill","red"));
    </script>"#,
    );
    pictured(&mut app);
    let nodes = picture_nodes(&app);
    assert_eq!(nodes.len(), 1);
    assert_eq!(fits(&app), vec![(nodes[0], 24, 12)]);
    let pixels = window_pixels(&mut app);
    let (x, y) = picture_point(&app, nodes[0]);
    assert_eq!(pixel(&app, &pixels, (x - 9, y)), [0, 255, 255, 255]);
    assert_eq!(
        pixel(&app, &pixels, picture_point(&app, nodes[0])),
        [255, 0, 0, 255]
    );
    dispatch(&mut app);
    pictured(&mut app);
    let pixels = window_pixels(&mut app);
    assert_eq!(
        pixel(&app, &pixels, picture_point(&app, nodes[0])),
        [0, 0, 255, 255]
    );
    assert_eq!(table.urls(), [HERE]);
}

#[test]
fn inline_chart_variables_follow_the_page_and_repaint_at_the_same_size() {
    let (mut app, table) = visit(
        true,
        200,
        HTML,
        r#"
        <style>body { margin:0; --series: #006edb; --line:var(--series); }
        body.changed { --series:#a52a2a; }</style>
        <body>
        <svg width=24 height=24>
            <rect width=24 height=24 fill="var(--preferred,var(--line,red))"/>
        </svg>
        <svg width=24 height=24>
            <rect width=24 height=24 style="fill:VAR(--unknown, var(--series))"/>
        </svg>
        <svg width=24 height=24>
            <rect width=24 height=24 fill="var(--absent, lime)"/>
        </svg>
        <script>document.onclick=()=>document.body.className="changed"</script>"#,
    );
    for want in [[219, 110, 0, 255], [42, 42, 165, 255]] {
        if want[0] == 42 {
            dispatch(&mut app);
        }
        pictured(&mut app);
        let nodes = picture_nodes(&app);
        assert_eq!(nodes.len(), 3);
        let pixels = window_pixels(&mut app);
        let at = |i: usize| pixel(&app, &pixels, picture_point(&app, nodes[i]));
        assert_eq!(at(0), want);
        assert_eq!(at(1), want);
        assert_eq!(at(2), [0, 255, 0, 255]);
    }
    assert_eq!(table.urls(), [HERE]);
}

#[test]
fn inline_svg_palettes_mix_colors_without_leaking_into_the_page() {
    let (mut app, table) = visit(
        true,
        200,
        HTML,
        r##"
    <style>body { margin:0; --base: blue }</style>
    <body>
    <svg width="24" height="24">
      <defs id="target"></defs>
      <rect width="24" height="24" fill="color-mix(in srgb, var(--shade) 50%, white)"/>
    </svg>
    <svg width="24" height="24">
      <rect width="24" height="24" fill="var(--shade,red)"/>
    </svg>
    <script>
      const style=document.createElement("style");
      style.textContent='@import "/skip.css"; :root {--shade:var(--base); --ignored:url(/skip.png)} body{display:none}';
      document.getElementById("target").appendChild(style);
    </script>"##,
    );
    pictured(&mut app);
    let nodes = picture_nodes(&app);
    assert_eq!(nodes.len(), 2);
    let pixels = window_pixels(&mut app);
    let at = |i: usize| pixel(&app, &pixels, picture_point(&app, nodes[i]));
    assert_eq!(at(0), [255, 128, 128, 255]);
    assert_eq!(at(1), [0, 0, 255, 255]);
    assert_eq!(table.urls(), [HERE]);
}

#[test]
fn an_svg_image_paints_shapes_without_the_inline_label_face() {
    let (mut app, table) = visit(
        true,
        200,
        HTML,
        concat!(
            r#"<body style="margin:0"><img style="display:block" src="data:image/svg+xml,"#,
            "%3Csvg%20xmlns='http://www.w3.org/2000/svg'%20width='8'%20height='16'%3E",
            "%3Crect%20width='8'%20height='16'%20fill='lime'/%3E",
            "%3Ctext%20font-size='16'%20y='13'%20fill='blue'%3EA%3C/text%3E%3C/svg%3E",
            r#"">"#,
        ),
    );
    pictured(&mut app);
    let nodes = picture_nodes(&app);
    assert_eq!(nodes.len(), 1);
    let pixels = window_pixels(&mut app);
    let (x, y) = picture_point(&app, nodes[0]);
    for row in 0..16 {
        for column in 0..8 {
            assert_eq!(
                pixel(&app, &pixels, (x + column - 4, y + row - 8)),
                [0, 255, 0, 255],
                "{column},{row}"
            );
        }
    }
    assert_eq!(table.urls(), [HERE]);
}

#[test]
fn inline_chart_labels_paint_and_update_the_measured_run() {
    let (mut app, table) = visit(
        true,
        200,
        HTML,
        r##"<body style="margin:0">
        <svg width="24" height="16" style="display:block"><rect width="24" height="16" fill="white"/>
        <text id="label" font-size="16" fill="#006edb" x="12" y="13" text-anchor="middle">A</text></svg><p>Change label</p>
        <script>
        const label=document.getElementById("label");
        if(label.getBBox().width!==8 || label.getComputedTextLength()!==8)throw 1;
        document.onclick=()=>label.textContent="B";
        </script>"##,
    );
    let face = td_ui::font::pinned().unwrap();
    for scalar in ['A', 'B'] {
        if scalar == 'B' {
            dispatch(&mut app);
        }
        pictured(&mut app);
        let nodes = picture_nodes(&app);
        assert_eq!(nodes.len(), 1);
        let pixels = window_pixels(&mut app);
        let (x, y) = picture_point(&app, nodes[0]);
        for row in 0..16 {
            for column in 0..8 {
                let on = face.pixel(face.index(scalar), column, row);
                let want = if on { [219, 110, 0, 255] } else { [255; 4] };
                assert_eq!(
                    pixel(&app, &pixels, (x + column as i64 - 4, y + row as i64 - 8)),
                    want,
                    "{scalar} at {column},{row}"
                );
            }
        }
    }
    assert_eq!(table.urls(), [HERE]);
}

mod compatibility;
mod computed;
mod controls;
mod destinations;
mod foreign;
mod geometry;
mod left_out;
mod navigator;
mod policy;
mod resources;
mod sheets;
mod submission;
mod text;
mod window;
mod workers;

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
    // The poll that finishes navigation can also post a timer. Leave its
    // result pending for the first input even if the renderer finishes now.
    if app.current.relayout.is_some() || app.current.again {
        relaid(&mut app);
    }
    (app, table)
}

fn dispatch(app: &mut App) {
    app.click_at(point(app, 0, 1), 5000);
    assert!(app.current.task.is_some());
    let deadline = Instant::now() + WAIT;
    while app.current.task.is_some() {
        assert!(Instant::now() < deadline, "click not answered");
        app.poll(0);
        if app.current.task.is_some() {
            std::thread::sleep(Duration::from_millis(2));
        }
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
        &[
            HTML[0],
            (
                "content-security-policy",
                "img-src 'none'; style-src 'none'",
            ),
        ],
        r#"
        <link rel=stylesheet href="https://elsewhere.example/theme">
        <style>.hide{display:none} p{background-image:url(/bg)}</style>
        <p id=t>before</p><p id=u>visible</p><img src=/image>
        <script src=https://elsewhere.example/external></script>
        <script>
        const t=document.getElementById('t');
        if(typeof fetch==='function' && document.cookie==='') {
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
    assert!(fits(&app).is_empty() && app.current.fonts.is_none());
    // What the page's policy keeps out is said, not left out in silence.
    let status = app.status_text();
    assert!(
        status.contains("the page's picture is not shown"),
        "{status}"
    );
    assert!(status.contains("style sheets was not applied"), "{status}");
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

// Wait for an actual start, then advance only the window's test clock.
pub(super) fn advance_past_warning(app: &mut App) {
    app.clock.fixed = Some(0);
    wait(app, |app| {
        app.script_activity().is_some_and(|a| a.slow(u64::MAX))
    });
    assert!(!app.warn_script());
    let now = u64::try_from(app.clock.epoch.elapsed().as_millis()).unwrap();
    app.clock.fixed = Some(now.saturating_add(td_js_web::SLOW_TASK_MS));
}

#[test]
fn a_slow_startup_task_can_be_stopped_without_publishing() {
    let html = "<p>before</p><script>document.body.textContent='never';while(true){}</script>";
    let mut app = app_over(Arc::new(site().page(HERE, "text/html", html)));
    app.script = true;
    app.open("https://example.org/");
    settle(&mut app);
    let before = page_text(&app);
    app.open(HERE);
    advance_past_warning(&mut app);
    app.poll(0);
    assert_eq!(app.status_text(), "Slow page script. Escape stops it.");
    key(&mut app, "Escape");
    assert!(app.loading.is_none());
    drained(&app.renderer);
    app.poll(0);
    assert!(!app.warn_script());
    assert_eq!(page_text(&app), before);
}

#[test]
fn a_slow_load_preserves_address_edits_and_their_suggestions() {
    let dir = td_fs::TempDir::new("td-web-slow-address").unwrap();
    let table = Arc::new(site().page(HERE, "text/html", "<script>while(true){}</script>"));
    let mut app = app_with_profile(table, &dir);
    app.script = true;
    typed(&mut app, "example.org/");
    app.open(HERE);
    key(&mut app, "C-l");
    advance_past_warning(&mut app);
    // Until the poll, Escape still belongs to the address editor.
    assert!(!app.slow);
    key(&mut app, "Escape");
    assert!(app.loading.is_some());
    app.poll(0);
    key(&mut app, "C-l");
    for c in ["Backspace", "e", "x", "a"] {
        key(&mut app, c);
    }
    assert!(app.suggestions.is_some());
    key(&mut app, "Escape");
    assert!(app.loading.is_none() && !app.slow);
    assert_eq!(app.focus, Focus::Address);
    assert_eq!(app.address.text(), "exa");
    assert!(app.suggestions.is_some());
    key(&mut app, "Escape");
    assert!(app.suggestions.is_none());
}

#[test]
fn a_slow_task_yields_the_status_row_to_editors_prompts_and_choosers() {
    let mut app = timer_page("setTimeout(()=>{while(true){}},0)");
    advance_past_warning(&mut app);
    app.poll(0);
    for focus in [Focus::Find, Focus::Folder, Focus::Encoding] {
        app.focus = focus;
        assert!(!app.warn_script());
        key(&mut app, "Escape");
        assert_eq!(app.focus, Focus::Page);
        assert!(app.current.task.is_some());
    }
    app.current.pending = Some((Pending::Resend(Motion::Reload), RESEND_PROMPT));
    app.message = Some(Cow::Borrowed(RESEND_PROMPT));
    assert_eq!(app.status_text(), RESEND_PROMPT);
    key(&mut app, "Escape");
    assert!(app.current.task.is_some());
    app.importing = Some(Importing {
        answer: mpsc::channel().1,
        gone: BudgetShared::new(&app.window_budget, AtomicBool::new(false)).unwrap(),
    });
    assert!(!app.warn_script());
    app.importing = None;
    app.current.picking = Some(Picking {
        node: by_id(&app, "t"),
        answer: mpsc::channel().1,
        gone: BudgetShared::new(&app.window_budget, AtomicBool::new(false)).unwrap(),
    });
    assert!(!app.warn_script());
    app.current.picking = None;
    app.poll(0);
    key(&mut app, "Escape");
    assert!(app.current.task.is_none());
}

#[test]
fn a_slow_native_callback_warns_and_stops_without_a_slice_boundary() {
    let mut app = timer_page(
        "setTimeout(()=>Promise.resolve().then(()=>[1].forEach(()=>{
            t.textContent='never';while(true){}
        })), 0);",
    );
    advance_past_warning(&mut app);
    app.redraw = false;
    app.poll(0);
    assert!(app.needs_redraw());
    assert_eq!(app.status_text(), "Slow page script. Escape stops it.");
    key(&mut app, "C-l");
    assert_eq!(app.focus, Focus::Address);
    key(&mut app, "Escape");
    assert_eq!(app.status_text(), "script stopped");
    drained(&app.renderer);
    app.poll(0);
    assert!(app.current.task.is_none());
    assert!(!app.current.doc.script.as_ref().unwrap().running());
    assert_eq!(page_text(&app).trim(), "start");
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
            "<a href=/a id=t>link</a><script>document.onclick=()=>{}</script>",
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
            states: None,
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
    let (mut app, _) = visit(true,200,HTML,"<div style='position:relative;height:60px'><a href=/a>link</a><div id=top style='position:absolute;inset:0;z-index:1'></div></div><input id=p type=password value=pw><script>document.onclick=()=>{}</script>");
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
fn a_timer_waits_for_a_toolbar_release() {
    let mut app = timer_page("setTimeout(()=>{},60000)");
    for x in [160, 80] {
        assert!(app.timer_wait().is_some());
        app.mouse(PointerPhase::Press, (x, 10), false);
        drained(&app.renderer);
        app.poll(0);
        assert!(app.current.task.is_none() && app.timer_wait().is_none());
        app.input(
            Input::Wheel {
                rows: 1,
                columns: 0,
            },
            &mut Board::default(),
        );
        assert!(app.timer_wait().is_none());
        app.mouse(PointerPhase::Release, (260, 10), false);
        assert!(app.timer_wait().is_some());
    }
    key(&mut app, "Escape");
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

#[test]
fn shared_address_limit_for_script_redirects_and_module_parents() {
    let dir = format!("https://example.org/{}/", "s".repeat(6000));
    let child = format!("{dir}child.js");
    let module = format!("{dir}entry.js");
    let classic = format!("{dir}classic.js");
    let table = Arc::new(Table::default()
        .page(HERE,"text/html",&format!("<p id=x>start</p><script src='/go'></script><script type=module src='{module}'></script>"))
        .redirect("https://example.org/go",&classic)
        .page(&classic,"text/javascript","document.getElementById('x').textContent='classic'")
        .page(&module,"text/javascript","import './child.js'")
        .page(&child,"text/javascript","document.getElementById('x').textContent+=' module'"));
    let mut app = app_over(table.clone());
    app.script = true;
    app.open(HERE);
    settle(&mut app);
    assert_eq!(page_text(&app).trim(), "classic module");
    assert_eq!(table.urls().len(), 5);
}

#[test]
fn same_origin_classics_share_the_inline_queue() {
    let table = Arc::new(
        Table::default()
            .reply(
                HERE,
                200,
                &[
                    ("content-type", "text/html"),
                    ("set-cookie", "k=v; Secure; HttpOnly"),
                ],
                br#"<p id=t>before</p><base href=/assets/>
            <script>const t=document.getElementById('t'); t.textContent='a'</script>
            <script defer src='first.js'>throw 1</script>
            <script>t.textContent+='d'</script>
            <script src='/last.js'></script>"#,
            )
            .redirect("https://example.org/assets/first.js", "next.js")
            .page(
                "https://example.org/assets/next.js",
                "text/javascript",
                "t.textContent+='b';queueMicrotask(()=>t.textContent+='c')",
            )
            .page(
                "https://example.org/last.js",
                "application/javascript; charset=utf-8",
                "t.textContent+='é';t.addEventListener('click',()=>t.textContent+='!')",
            ),
    );
    let mut app = app_over(table.clone());
    app.script = true;
    app.open(HERE);
    settle(&mut app);
    assert_eq!(page_text(&app).trim(), "abcdé");
    let mut urls = table.urls();
    assert_eq!(urls.remove(0), HERE);
    urls.sort();
    assert_eq!(
        urls,
        [
            "https://example.org/assets/first.js",
            "https://example.org/assets/next.js",
            "https://example.org/last.js"
        ]
    );
    assert!(table
        .sent()
        .iter()
        .skip(1)
        .all(|(_, cookie)| cookie == "k=v"));
    assert!(asks(&table, ".js")
        .iter()
        .all(|(_, ask)| ask.public && ask.limit == 4 << 20 && ask.deadline.is_some()));
    assert_eq!(app.slots.out(), 0);
    dispatch(&mut app);
    assert_eq!(page_text(&app).trim(), "abcdé!");
}

#[test]
fn cross_origin_and_blocked_hops_are_never_asked() {
    let markup = r#"
        <p id=t>start</p>
        <script>
            const t=document.getElementById('t');
            document.getElementById('s').addEventListener('error',()=>t.textContent+='!');
        </script>
        <script src='//other.example.org/a'></script>
        <script src='https://example.org:444/b'></script>
        <script src='http://example.org/c'></script>
        <script src='data:text/javascript,alert(1)'></script>
        <script src='https://user@example.org/d'></script>
        <script src='/bad'></script>
        <script id=s src='/go'></script>
        <script src='/hop'></script>
        <script src='/duplicate'></script>
        <script src='/ok'></script>
    "#;
    let table = Arc::new(
        Table::default()
            .page(HERE, "text/html", markup)
            .redirect("https://example.org/go", "https://other.example.org/js")
            .redirect("https://example.org/hop", "/bad")
            .reply(
                "https://example.org/duplicate",
                302,
                &[("location", "/first"), ("location", "/second")],
                b"",
            )
            .page(
                "https://example.org/ok",
                "text/javascript",
                "t.textContent+='ok'",
            ),
    );
    let mut app = blocking_app(&table, "||example.org/bad$script\n");
    app.script = true;
    app.open(HERE);
    settle(&mut app);
    let mut urls = table.urls();
    assert_eq!(urls.remove(0), HERE);
    urls.sort();
    assert_eq!(
        urls,
        [
            "https://example.org/duplicate",
            "https://example.org/go",
            "https://example.org/hop",
            "https://example.org/ok"
        ]
    );
    assert_eq!(page_text(&app).trim(), "start!ok");
}

#[test]
fn script_admission_precedes_every_external_request() {
    let markup = "<script src='/x.js'></script>";
    let policy = [
        ("content-type", "text/html"),
        ("content-security-policy", ""),
    ];
    for (enabled, status, headers, tail) in [
        (false, 200, HTML, ""),
        (true, 206, HTML, ""),
        (true, 200, &policy, ""),
        (true, 200, HTML, "<meta http-equiv=content-security-policy>"),
        (true, 200, HTML, "<base href='https://elsewhere.example/'>"),
    ] {
        let (_, table) = visit(enabled, status, headers, &format!("{markup}{tail}"));
        assert_eq!(table.urls(), [HERE]);
    }
    // Such a base is none, and the page's own address stands.
    let html = format!("{markup}<base href='javascript:'>");
    let (_, table) = visit(true, 200, HTML, &html);
    assert_eq!(table.urls(), [HERE, "https://example.org/x.js"]);
    let (mut app, table) = visit(
        true,
        200,
        HTML,
        r#"<script type=module async integrity=missing src=/x></script>
        <script type=module integrity=missing src=/x></script>
        <script type=module charset=utf-8 src=/x></script>
        <script integrity=missing src=/x></script><script async charset=latin1 src=/x></script>
        <script charset=latin1 src=/x></script><script nomodule src=/x></script>
        <script>const s=document.createElement('script');s.textContent='throw 1';document.body.appendChild(s)</script>"#,
    );
    wait(&mut app, |app| {
        app.current.task.is_none()
            && app
                .current
                .doc
                .script
                .as_ref()
                .is_none_or(|s| s.request.is_none())
    });
    assert_eq!(table.urls(), [HERE]);
    let table = Arc::new(Table::default().page("http://example.org/script", "text/html", markup));
    let mut app = app_over(table.clone());
    app.script = true;
    app.open("http://example.org/script");
    settle(&mut app);
    assert_eq!(table.urls(), ["http://example.org/script"]);
}

#[test]
fn partial_ambiguous_or_non_script_responses_are_not_executed() {
    let js = ("content-type", "text/javascript");
    let table = Arc::new(
        Table::default()
            .page(
                HERE,
                "text/html",
                r#"
        <p id=t>start</p>
        <script>const t=document.getElementById('t')</script>
        <script src=/a></script><script src=/b></script><script src=/c></script>
        <script src=/d></script><script src=/e></script><script src=/f></script>
        <script src=/g></script><script src=/h></script><script src=/i></script>
        <script>t.textContent+='done'</script>"#,
            )
            .reply("https://example.org/a", 206, &[js], b"t.textContent+='a'")
            .reply(
                "https://example.org/b",
                200,
                &[js, js],
                b"t.textContent+='b'",
            )
            .reply(
                "https://example.org/c",
                200,
                &[js, ("content-range", "bytes 1-2/3")],
                b"t.textContent+='c'",
            )
            .page("https://example.org/d", "image/png", "t.textContent+='d'")
            .page("https://example.org/e", "text/plain", "t.textContent+='e'")
            .page(
                "https://example.org/f",
                "text/javascript; charset=utf-16le",
                "t.textContent+='f'",
            )
            .reply(
                "https://example.org/g",
                200,
                &[js],
                b"t.textContent+='g'//\xff",
            )
            .page(
                "https://example.org/h",
                "application/javascript",
                "\u{feff}t.textContent+='h'",
            )
            .reply("https://example.org/i", 200, &[], b"t.textContent+='i'"),
    );
    let mut app = app_over(table.clone());
    app.script = true;
    app.open(HERE);
    settle(&mut app);
    assert_eq!(table.urls().len(), 10);
    assert_eq!(page_text(&app).trim(), "starthdone");
}

#[test]
fn stopped_script_load_keeps_no_cookie_or_request_queue() {
    let first = "https://example.org/a";
    let held = [
        first,
        "https://example.org/b",
        "https://example.org/c",
        "https://example.org/d",
    ];
    let table = Table::default()
        .page(
            HERE,
            "text/html",
            "<script src=/a></script><script src=/b></script>\
             <script src=/c></script><script src=/d></script><script src=/never></script>",
        )
        .reply(
            first,
            200,
            &[
                ("content-type", "text/javascript"),
                ("set-cookie", "late=1"),
            ],
            b"0",
        )
        .page("https://example.org/next", "text/plain", "next");
    let (gate, release) = gate(table, &held);
    let mut app = app_over(gate.clone());
    app.script = true;
    app.open(HERE);
    wait(&mut app, |_| out(&gate) > held.len());
    assert_eq!(app.slots.out(), held.len());
    assert!(!app.script_activity().unwrap().slow(u64::MAX));
    app.poll(0);
    assert!(!notes(&mut app).contains("loading styles"));
    key(&mut app, "Escape");
    assert!(app.loading.is_none());
    drop(release);
    idle(&app);
    slots_free(&app);
    let mut urls = started(&gate);
    assert_eq!(urls.remove(0), HERE);
    urls.sort();
    assert_eq!(urls, held);
    typed(&mut app, "example.org/next");
    assert_eq!(gate.table.sent().last().unwrap().1, "");
}

#[test]
fn one_hundred_small_scripts_preserve_the_inline_queue() {
    let foreign = "<script src='//other.example/script'></script>".repeat(32);
    let scripts = "<script src=/counter></script>".repeat(100);
    let html = format!(
        "<p id=t>.</p><script>let n=0</script>{foreign}{scripts}\
         <script>document.getElementById('t').textContent=String(n)</script>"
    );
    let table = Arc::new(Table::default().page(HERE, "text/html", &html).page(
        "https://example.org/counter",
        "text/javascript",
        "n++",
    ));
    let mut app = app_over(table.clone());
    app.script = true;
    app.open(HERE);
    settle(&mut app);
    assert_eq!(table.urls().len(), 101);
    assert_eq!(page_text(&app).trim(), "100");
}

#[test]
fn classic_source_encoding_is_unambiguous() {
    let table = Arc::new(
        Table::default()
            .page(
                HERE,
                "text/html; charset=windows-1252",
                r#"
        <p id=t>start</p>
        <script>const t=document.getElementById('t')</script>
        <script src=/a></script><script src=/b></script>
        <script src=/c></script><script src=/d></script>
        <script src=/e></script><script src=/f></script>"#,
            )
            .page(
                "https://example.org/a",
                "text/javascript",
                "t.textContent+='a'",
            )
            .page(
                "https://example.org/b",
                "text/javascript",
                "t.textContent+='é'",
            )
            .page(
                "https://example.org/c",
                "text/javascript; charset=\"utf-8\"",
                "t.textContent+='ç'",
            )
            .page(
                "https://example.org/d",
                "text/javascript; charset=utf8;",
                "t.textContent+='δ'",
            )
            .page(
                "https://example.org/e",
                "text/javascript; charset = utf-8",
                "t.textContent+='error'",
            )
            .page(
                "https://example.org/f",
                "text/javascript; charset=utf-8; charset=utf-8",
                "t.textContent+='error'",
            ),
    );
    let mut app = app_over(table);
    app.script = true;
    app.open(HERE);
    settle(&mut app);
    assert_eq!(page_text(&app).trim(), "startaçδ");
}

#[test]
fn snapshots_reuse_unchanged_nodes_but_keep_fields_and_attributes_independent() {
    use td_page::controls::Public;
    let padding = "<span>x</span>".repeat(96);
    let html = format!(
        r#"<p id=x>tap</p><input id=q>
        {padding}<span id=middle>present</span>{padding}
        <script>
            const x=document.getElementById('x');
            const q=document.getElementById('q');
            q.value='old';
            let edits=0;
            x.addEventListener('click',()=>{{
                if (++edits===1) q.value='new';
                else x.setAttribute('title','changed');
            }});
        </script>"#
    );
    let (mut app, _) = visit(true, 200, HTML, &html);
    let x = by_id(&app, "x");
    let q = by_id(&app, "q");
    let middle = by_id(&app, "middle");
    let first = app.current.doc.page().unwrap().tree.try_clone().unwrap();
    dispatch(&mut app);
    let second = app.current.doc.page().unwrap().tree.try_clone().unwrap();
    assert_eq!(first.public(q), Some(Public::Text("old")));
    assert_eq!(second.public(q), Some(Public::Text("new")));
    dispatch(&mut app);
    let third = laid(&app).tree();
    let title = |doc: &td_html::document::Document| {
        doc.node(x).unwrap().element().unwrap().attribute("title") == Some("changed")
    };
    assert!(!title(first.document()));
    assert!(!title(second.document()));
    assert!(title(third.document()));
    assert_eq!(third.public(q), Some(Public::Text("new")));
    let original = first.document();
    for doc in [second.document(), third.document()] {
        assert!(doc.budget().ptr_eq(original.budget()));
        assert!(std::ptr::eq(
            doc.node(middle).unwrap(),
            original.node(middle).unwrap()
        ));
    }
    assert!(std::ptr::eq(
        second.document().node(x).unwrap(),
        original.node(x).unwrap()
    ));
    assert!(!std::ptr::eq(
        third.document().node(x).unwrap(),
        original.node(x).unwrap()
    ));
}

const FIRST_SCRIPT: &str = "https://example.org/first";
const SECOND_SCRIPT: &str = "https://example.org/second";

fn two_classics() -> Table {
    Table::default()
        .page(
            HERE,
            "text/html",
            "<p id=t>.</p><script src=/first></script><script src=/second></script>",
        )
        .page(
            FIRST_SCRIPT,
            "text/javascript",
            "const t=document.getElementById('t');t.textContent='a'",
        )
        .page(SECOND_SCRIPT, "text/javascript", "t.textContent+='b'")
}

#[test]
fn an_unclaimed_preview_releases_its_queue_on_the_render_thread() {
    let url = "https://example.org/unclaimed-preview";
    let table = Table::default().page(
        url,
        "text/html",
        "<p>visible</p><script src=/first></script>",
    );
    let (gate, release) = gate(table, &[url]);
    let dropped = crate::document::tests::watch(url);
    let mut app = app_over(gate.clone());
    app.script = true;
    app.open(url);
    wait(&mut app, |_| out(&gate) == 1);
    drop(app.loading.as_mut().unwrap().answer.take());
    release.send(()).unwrap();
    let name = dropped_by(&mut app, &dropped);
    assert_eq!(name.as_deref(), Some("td-web render"));
    app.end_loading();
    idle(&app);
    assert_eq!(started(&gate), [url]);
}

#[test]
fn a_private_preview_never_reaches_ordinary_history() {
    for private in [true, false] {
        let dir = td_fs::TempDir::new("td-web-private-preview").unwrap();
        let mut app = app_with_profile(Arc::new(Table::default()), &dir);
        let table = Table::default().page(
            HERE,
            "text/html",
            "<title>First</title><p>visible</p><script src=/first></script>",
        );
        let (gate, release) = gate(table, &[FIRST_SCRIPT]);
        app.fetcher = gate.clone();
        app.script = true;
        if private {
            key(&mut app, "C-S-p");
        }
        assert_eq!(app.private, private);
        app.open(HERE);
        wait(&mut app, |a| a.current.doc.preview && out(&gate) == 2);
        key(&mut app, "C-S-p");
        release.send(()).unwrap();
        idle(&app);
        assert_ne!(app.private, private);
        assert!(app.current.doc.url.is_none());
        if private {
            assert!(history_rows(&app).is_empty());
        } else {
            assert_eq!(history_rows(&app), [format!("{HERE} First 1")]);
        }
    }
}

#[test]
fn final_title_replaces_preview_title_in_one_visit() {
    let dir = td_fs::TempDir::new("td-web-first-title").unwrap();
    let table = Table::default()
        .page(
            HERE,
            "text/html",
            "<title>First</title><p>preview</p><script src=/first></script>",
        )
        .page(FIRST_SCRIPT, "text/javascript", "document.title='Final'");
    let mut app = app_with_profile(Arc::new(table), &dir);
    app.script = true;
    app.open(HERE);
    settle(&mut app);
    assert_eq!(history_rows(&app), [format!("{HERE} Final 1")]);
}

#[test]
fn a_held_script_leaves_page_content_visible_and_can_be_stopped() {
    let table = Table::default().page(HERE,"text/html",r#"<title>Original</title><style>private</style><template>hidden</template>
        <p id=t>.</p><p hidden>hidden</p><input type=password value=secret><textarea>secret</textarea>
        <script>let hidden=1</script><script src=/first></script><script src=/second></script>"#);
    let from = "https://example.org/redirect";
    let (gate, release) = gate(table.redirect(from, HERE), &[FIRST_SCRIPT]);
    let mut app = app_over(gate.clone());
    app.script = true;
    app.open(from);
    wait(&mut app, |a| a.current.doc.preview && out(&gate) == 4);
    assert!(
        app.status_text().contains("/script"),
        "{}",
        app.status_text()
    );
    for _ in 0..5 {
        app.poll(0);
    }
    assert!(app.loading.is_some());
    assert_eq!(app.current.doc.title.as_deref(), Some("Original"));
    assert!(app.current.doc.page().is_some());
    assert_eq!(page_text(&app).trim(), ".");
    key(&mut app, "Escape");
    release.send(()).unwrap();
    idle(&app);
    slots_free(&app);
    assert_eq!(page_text(&app).trim(), ".");
}

#[test]
fn parking_a_preview_does_not_repeat_a_get_or_post() {
    struct Forms(Arc<Gate>);
    impl Fetcher for Forms {
        fn get(&self, url: &str, ask: Ask, cookie: &str) -> Result<Reply, String> {
            self.0.get(url, ask, cookie)
        }
        fn post(
            &self,
            url: &str,
            ask: Ask,
            cookie: &str,
            origin: &str,
            body: fetch::Body<'_>,
        ) -> Result<Reply, String> {
            self.0.table.post(url, ask, cookie, origin, body)
        }
    }
    for post in [false, true] {
        let form="<form action=/answer method=post><input name=t value=x><input type=submit id=go></form>";
        let answer = "https://example.org/answer";
        let key_url = if post {
            "POST https://example.org/answer"
        } else {
            answer
        };
        let table = Table::default()
            .page(HERE, "text/html", form)
            .page(
                key_url,
                "text/html",
                "<p>visible</p><script src=/first></script>",
            )
            .page(FIRST_SCRIPT, "text/javascript", "document.title='late'");
        let (gate, release) = gate(table, &[FIRST_SCRIPT]);
        let mut app = app_over(Arc::new(Forms(gate.clone())));
        app.script = true;
        app.open(HERE);
        settle(&mut app);
        if post {
            let at = on_control(&app, by_id(&app, "go"));
            app.mouse(PointerPhase::Press, at, false);
            app.mouse(PointerPhase::Release, at, false);
        } else {
            app.open(answer);
        }
        wait(&mut app, |a| {
            a.current.doc.preview && started(&gate).iter().any(|url| url == FIRST_SCRIPT)
        });
        assert_eq!(app.back.len(), 1);
        assert_eq!(app.current.posted.is_some(), post);
        key(&mut app, "C-t");
        release.send(()).unwrap();
        idle(&app);
        key(&mut app, "C-1");
        settle(&mut app);
        assert_eq!(page_text(&app).trim(), "visible");
        assert_eq!(app.back.len(), 1);
        assert_eq!(
            gate.table
                .urls()
                .iter()
                .filter(|u| u.ends_with("/answer"))
                .count(),
            1
        );
        assert_eq!(gate.table.posts.lock().unwrap().len(), usize::from(post));
        if post {
            key(&mut app, "C-r");
            assert!(app.prompted());
        }
    }
}

#[test]
fn a_silent_server_costs_one_file_and_the_next_batch_has_its_own_time() {
    const PAGE: &str = "https://stall.example/";
    const STALL: &str = "https://stall.example/stall";
    const OK: &str = "https://stall.example/ok";
    struct Silent(Table);
    impl Fetcher for Silent {
        fn get(&self, url: &str, ask: Ask, cookie: &str) -> Result<Reply, String> {
            if url == STALL {
                std::thread::sleep(
                    ask.deadline
                        .unwrap()
                        .saturating_duration_since(Instant::now()),
                );
                return Err(fetch::SLOW.into());
            }
            self.0.get(url, ask, cookie)
        }
    }
    let markup = format!(
        "<p id=t>.</p><script src=/stall></script>{}",
        "<script src=/ok></script>".repeat(5)
    );
    let table = Table::default().page(PAGE, "text/html", &markup).page(
        OK,
        "text/javascript",
        "document.getElementById('t').textContent+='a'",
    );
    let mut app = app_over(Arc::new(Silent(table)));
    app.script = true;
    app.open(PAGE);
    settle(&mut app);
    assert_eq!(page_text(&app).trim(), ".aaaaa");
    assert!(app.status_text().contains("1 script not run"));
    assert!(app.back.is_empty());
    slots_free(&app);
}

#[test]
fn a_timer_that_runs_out_of_memory_says_why_it_stopped() {
    let mut app = timer_page("setTimeout(()=>{let a=[];for(;;)a.push({a})},0)");
    wait(&mut app, |a| {
        a.current.doc.script.as_ref().is_some_and(|s| !s.running())
    });
    assert!(
        app.status_text().contains("script stopped: out of memory"),
        "{}",
        app.status_text()
    );
}

#[test]
fn gathered_sources_exhausting_script_memory_leave_the_markup() {
    let markup = format!(
        "<p>original</p>{}",
        "<script src=/large></script>".repeat(10)
    );
    let mut app = app(Table::default().page(HERE, "text/html", &markup).page(
        "https://example.org/large",
        "text/javascript",
        &" ".repeat(4 << 20),
    ));
    app.script = true;
    app.open(HERE);
    settle(&mut app);
    assert_eq!(page_text(&app).trim(), "original");
    assert!(
        app.status_text().contains("script stopped: out of memory"),
        "{}",
        app.status_text()
    );
}

#[test]
fn classics_can_share_one_remaining_slot() {
    let mut app = app(two_classics());
    let held: Vec<_> = (1..crate::pictures::PICTURE_SLOTS)
        .map(|_| {
            app.slots
                .take_within(crate::pictures::PICTURE_SLOTS)
                .unwrap()
        })
        .collect();
    app.script = true;
    app.open(HERE);
    settle(&mut app);
    assert_eq!(page_text(&app).trim(), "ab");
    assert_eq!(app.slots.out(), held.len());
}

#[test]
fn pending_classics_download_together_but_execute_in_order() {
    let (gate, release) = gate(two_classics(), &[FIRST_SCRIPT]);
    let mut app = app_over(gate.clone());
    app.script = true;
    app.open(HERE);
    let deadline = Instant::now() + WAIT;
    while !gate.table.urls().iter().any(|url| url == SECOND_SCRIPT) {
        assert!(
            Instant::now() < deadline,
            "second script waited for the first"
        );
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert_eq!(app.slots.out(), 2);
    release.send(()).unwrap();
    settle(&mut app);
    assert_eq!(page_text(&app).trim(), "ab");
    assert_eq!(app.slots.out(), 0);
}

pub(super) fn script_link(markup: &str) -> (App, Arc<Table>) {
    let pair = visit(true, 200, HTML, markup);
    pair.0.cookies.keep(
        &Url::parse(HERE).unwrap(),
        &[
            (
                "set-cookie".into(),
                "strict=1; SameSite=Strict; Secure".into(),
            ),
            ("set-cookie".into(), "lax=1; SameSite=Lax; Secure".into()),
        ],
    );
    pair
}

pub(super) fn assert_script_link(table: &Table) {
    assert_eq!(table.urls(), [HERE, "https://example.org/b"]);
    assert_eq!(table.sent()[1].1, "lax=1");
    assert!(table.reach()[1].1);
}

#[test]
fn anchor_links_changed_in_click_handlers_use_document_authority() {
    let (mut app, table) = script_link(
        "<a href=/a>go</a><script>
        document.querySelector('a').addEventListener('click',e=>e.currentTarget.href='/b');
    </script>",
    );
    dispatch(&mut app);
    assert_script_link(&table);
}

#[test]
fn anchor_links_written_before_input_use_document_authority() {
    for change in [
        "a.setAttribute('HREF','/b')",
        "a.href='/a';a.href='/b'",
        "a.outerHTML='<a href=/b>go</a>'",
        "a.toggleAttribute('rel')",
        "a.removeAttribute('target')",
        "document.querySelector('base').remove()",
        "a.target='_blank'",
    ] {
        let markup = format!(
            "<base href=/><a href=/b target=_self>go</a><script>
            const a=document.querySelector('a');{change};
        </script>"
        );
        let (mut app, table) = script_link(&markup);
        app.follow_link(0, false);
        settle(&mut app);
        assert_script_link(&table);
        assert_eq!(
            app.tabs.len(),
            if change.contains("_blank") { 2 } else { 1 }
        );
    }
    let (mut app, table) = script_link("<a href=/b>go</a><script>1</script>");
    app.follow_link(0, false);
    settle(&mut app);
    assert!(table.sent()[1].1.contains("strict=1"));
    assert!(!table.reach()[1].1);
}

#[test]
fn anchor_links_from_fragment_keep_restrictions_in_background_and_context_menu() {
    for menu in [false, true] {
        let (mut app, table) = script_link(
            r#"<main><a href=/a>go</a></main><script>
            document.querySelector("main").innerHTML="<a href=/b>go</a>";
        </script>"#,
        );
        if menu {
            let (x, y) = point(&app, 0, 1);
            app.input(Input::Context { x, y }, &mut Board::default());
            key(&mut app, "Return");
        } else {
            app.follow_link(0, true);
            app.poll(0);
            idle(&app);
            key(&mut app, "C-Tab");
        }
        settle(&mut app);
        assert_script_link(&table);
    }
}

#[test]
fn anchor_links_changed_by_script_cannot_ask_the_desktop_for_a_session() {
    let (app, _) = script_link(
        "<a href='td-mux://tdbox2/codex'>go</a><script>
        document.querySelector('a').setAttribute('rel','noopener');
    </script>",
    );
    assert!(app.linked_session(0).is_none());
}

#[test]
fn anchor_links_keep_their_restrictions_in_reader_view() {
    let (mut app, table) = script_link(
        "<article><h1>Header</h1><p><a href=/b>go</a></p></article>
       <script>document.querySelector('a').rel='noopener'</script>",
    );
    app.toggle_reader();
    settle(&mut app);
    assert!(app.reading.is_some());
    app.follow_link(0, false);
    settle(&mut app);
    assert_script_link(&table);
}

#[test]
fn anchor_links_follow_the_history_address_with_document_authority() {
    for (method, reader) in [("pushState", false), ("replaceState", true)] {
        let markup = format!(
            r#"<article><h1>Heading</h1><p><a href="b">go</a></p></article>
            <script>history.{method}(null,'','/chapter')</script>"#
        );
        let (mut app, table) = script_link(&markup);
        assert_eq!(
            app.current.visible_url().unwrap().path_and_query(),
            "/chapter"
        );
        if reader {
            app.toggle_reader();
            settle(&mut app);
            assert!(app.reading.is_some());
        }
        app.follow_link(0, false);
        settle(&mut app);
        assert_script_link(&table);
    }
}
