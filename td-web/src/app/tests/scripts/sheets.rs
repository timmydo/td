use super::*;

const THEME: &str = "https://example.org/theme.css";
const MAIN: &str = "https://example.org/main.js";
const CSS: &str = "text/css";
const JS: &str = "text/javascript";
const HIDDEN: &str = ".hidden{display:none}";
const INLINE: &str = "<link rel=stylesheet href='/theme.css'><p>click</p><p class=hidden>extra</p><script>1</script>";

fn styled(site: Table) -> (App, Arc<Table>) {
    let table = Arc::new(site);
    let mut app = app_over(table.clone());
    app.script = true;
    app.open(HERE);
    settle(&mut app);
    relaid(&mut app);
    assert!(app.current.doc.script.is_some());
    (app, table)
}

#[test]
fn script_startup_cannot_spend_the_wait_for_the_first_stylesheet() {
    const EXTERNAL:&str="<link rel=stylesheet href='/theme.css'><p>click</p><p class=hidden>extra</p><script src='/main.js'></script>";
    for (html, script, wait, expected) in [
        (INLINE, true, subresource::STYLE_WAIT, &[THEME][..]),
        (EXTERNAL, true, subresource::STYLE_WAIT, &[MAIN, THEME][..]),
        (INLINE, true, Duration::ZERO, &[][..]),
        (EXTERNAL, true, Duration::ZERO, &[MAIN][..]),
        (INLINE, false, subresource::STYLE_WAIT, &[][..]),
    ] {
        let site = Arc::new(
            Table::default()
                .page(THEME, CSS, HIDDEN)
                .page(MAIN, JS, "1"),
        );
        let mut app = app_over(site.clone());
        let grant = script.then(|| {
            app.storage
                .grant(
                    app.renderer.budget(),
                    &mut app.tab,
                    &app.cookies,
                    app.clock.epoch,
                )
                .unwrap()
        });
        let stopped = Arc::new(AtomicBool::new(false));
        let made = app
            .renderer
            .navigated_as(
                app.renderer.budget(),
                Url::parse(HERE).unwrap(),
                200,
                (Some("text/html"), None, false, grant),
                html.as_bytes().to_vec(),
                app.want(),
                document::Delivery::default(),
                &stopped,
            )
            .unwrap()
            .ok()
            .unwrap();
        let Made::Styles(styling) = made else {
            panic!("expected sheet collection")
        };
        // Model a first snapshot arriving after the reply's original deadline.
        let came = Instant::now() - subresource::STYLE_WAIT - Duration::from_secs(1);
        let (waiting, notification) = mpsc::channel();
        app.current.doc = subresource::gather(
            &app.blocking,
            &Tally::new(&app.window_budget).unwrap(),
            &app.fetcher,
            &app.cookies,
            &app.renderer,
            &app.slots,
            styling,
            &waiting,
            came,
            wait,
            &stopped,
        )
        .unwrap();
        assert_eq!(app.current.doc.script.is_some(), script);
        assert_eq!(site.urls(), expected);
        let expect = expected.contains(&THEME);
        assert_eq!(notification.try_recv().is_ok(), expect);
        assert_eq!(!page_text(&app).contains("extra"), expect);
    }
}

#[test]
fn startup_uses_the_first_snapshot_and_keeps_styles_across_edits() {
    let html = "<link rel=stylesheet id=unused href='/absent.css'>
        <link rel=stylesheet href='/theme.css'><p id=t>pending</p>
        <p class=hidden>extra</p><p id=q>present</p><script type=module src='/main.js'></script>";
    let js = "let unused=document.getElementById('unused');
        unused.parentNode.removeChild(unused);
        let t=document.getElementById('t');
        t.textContent='ready';
        t.addEventListener('click',()=>{
            t.textContent='changed';
            document.getElementById('q').classList.add('quiet');
        });";
    let final_url = "https://example.org/site/style.css";
    let imported = "https://example.org/site/muted.css";
    let (mut app, table) = styled(
        site()
            .page(HERE, "text/html", html)
            .page(MAIN, JS, js)
            .redirect(THEME, final_url)
            .page(final_url, CSS, "@import 'muted.css';.hidden{display:none}")
            .page(imported, CSS, ".quiet{display:none}"),
    );
    assert!(page_text(&app).contains("ready"));
    assert!(page_text(&app).contains("present"));
    assert!(!page_text(&app).contains("extra"));
    resize(&mut app, 640);
    dispatch(&mut app);
    assert_eq!(page_text(&app).trim(), "changed");
    assert_eq!(table.urls(), [HERE, MAIN, THEME, final_url, imported]);
}

#[test]
fn changed_sources_stop_applying_without_more_requests() {
    for change in ["b.parentNode.removeChild(b)", "s.parentNode.removeChild(s)"] {
        let html = format!(
            "<base id=b href='/'><base href='/other/'><link id=s rel=stylesheet href='theme.css'>
            <p>click</p><p class=hidden>extra</p>
            <script>let s=document.getElementById('s'),b=document.getElementById('b');
                document.addEventListener('click',()=>{{{change}}});</script>"
        );
        let (mut app, table) = styled(
            site()
                .page(HERE, "text/html", &html)
                .page(THEME, CSS, HIDDEN),
        );
        assert_eq!(page_text(&app).trim(), "click");
        dispatch(&mut app);
        assert!(page_text(&app).contains("extra"), "{change}");
        assert_eq!(table.urls(), [HERE, THEME]);
    }
}

#[test]
fn inline_imports_are_released_when_style_text_changes() {
    let html = "<style id=s>@import '/theme.css';</style>
        <p>click</p><p class=hidden>extra</p>
        <script>document.addEventListener('click',()=>{
            document.getElementById('s').textContent='@import \"/other.css\";';
        });</script>";
    let (mut app, table) = styled(
        site()
            .page(HERE, "text/html", html)
            .page(THEME, CSS, HIDDEN),
    );
    assert_eq!(page_text(&app).trim(), "click");
    dispatch(&mut app);
    assert!(page_text(&app).contains("extra"));
    assert_eq!(table.urls(), [HERE, THEME]);
}

#[test]
fn policy_constrains_links_and_imports_before_fetch() {
    let csp = "content-security-policy";
    for (policy, allowed) in [
        ("style-src 'self'", true),
        ("default-src 'self'; script-src 'unsafe-inline'", true),
        ("style-src 'none'; style-src-elem 'self'", true),
        ("style-src 'self'; style-src-elem 'none'", false),
        (
            "default-src 'none'; script-src 'unsafe-inline'; connect-src 'self'",
            false,
        ),
        ("style-src 'self'; connect-src 'none'", true),
        ("style-src 'nonce-a'", false),
        ("style-src 'none'; style-src 'self'", false),
    ] {
        let (app, table) = styled(
            site()
                .reply(HERE, 200, &[HTML[0], (csp, policy)], INLINE.as_bytes())
                .page(THEME, CSS, HIDDEN),
        );
        assert_eq!(table.urls().len(), if allowed { 2 } else { 1 }, "{policy}");
        assert_ne!(page_text(&app).contains("extra"), allowed, "{policy}");
    }
    for markup in [
        "<link rel=stylesheet href='/theme.css'>\
         <meta http-equiv=Content-Security-Policy content=\"style-src 'none'\">",
        "<style>@import '/theme.css';</style>",
    ] {
        let html = format!("{markup}<script>1</script>");
        let (_, table) = styled(site().reply(
            HERE,
            200,
            &[HTML[0], (csp, "style-src 'self'")],
            html.as_bytes(),
        ));
        assert_eq!(table.urls(), [HERE]);
    }
}

#[test]
fn a_sheet_is_asked_only_as_it_reads_and_respects_blocking() {
    let html = "<link rel=stylesheet href='/theme.css'>
        <link rel=stylesheet href='https://example.org:444/alternate.css'>
        <link rel=stylesheet href='/bad.css' integrity=unsupported>
        <link rel=stylesheet href='data:text/css,.hidden%7Bdisplay:none%7D'>
        <link rel=stylesheet href='https://user@example.org/auth.css'>
        <p class=hidden>shown</p><script>1</script>";
    let away = "https://example.org/away.css";
    let table = Arc::new(
        site()
            .page(HERE, "text/html", html)
            .page(
                THEME,
                CSS,
                "@import '/away.css';@import 'https://other.example/lib';@import '/blocked.css';",
            )
            .redirect(away, "https://other.example/style.css"),
    );
    let mut app = blocking_app(&table, "||example.org/blocked.css$stylesheet\n");
    app.script = true;
    app.open(HERE);
    settle(&mut app);
    assert_eq!(page_text(&app).trim(), "shown");
    let mut urls = table.urls();
    urls.sort();
    let mut asked = [
        HERE,
        THEME,
        away,
        "https://example.org:444/alternate.css",
        "https://other.example/lib",
        "https://other.example/style.css",
    ];
    asked.sort_unstable();
    assert_eq!(urls, asked);
    assert_eq!(app.current.tally.as_ref().unwrap().count(), 1);
}

#[test]
fn http_and_wrong_mime_give_no_sheet() {
    for (url, count) in [(HERE, 2), ("http://example.org/script", 1)] {
        let table = site().page(url, "text/html", INLINE);
        let pages = Arc::new(table.page(THEME, "text/plain", HIDDEN));
        let mut app = app_over(pages.clone());
        app.script = true;
        app.open(url);
        settle(&mut app);
        assert!(app.current.doc.script.is_some());
        assert!(page_text(&app).contains("extra"));
        assert_eq!(pages.urls().len(), count);
    }
}

#[test]
fn cancelled_startup_never_follows_a_sheet_redirect() {
    let document = "https://example.org/cancel-sheets";
    let table = site()
        .page(
            document,
            "text/html",
            "<link rel=stylesheet href='/theme.css'><script src='/main.js'></script>",
        )
        .page(MAIN, JS, "document.title='waiting'")
        .redirect(THEME, "/late.css");
    let (gate, release) = gate(table, &[THEME]);
    let dropped = crate::document::tests::watch(document);
    let mut app = app_over(gate.clone());
    app.script = true;
    typed(&mut app, "example.org");
    app.open(document);
    asked(&mut app, &gate, THEME);
    wait(&mut app, |a| a.status_text().starts_with("loading styles"));
    key(&mut app, "Escape");
    dropped_by(&mut app, &dropped);
    release.send(()).unwrap();
    slots_free(&app);
    assert!(!started(&gate).iter().any(|url| url.ends_with("/late.css")));
    assert_eq!(
        app.current.doc.url.as_ref().unwrap().text(),
        "https://example.org/"
    );
}

#[test]
fn scripts_require_a_complete_and_unambiguous_css_response() {
    let kind = ("content-type", CSS);
    for (status, headers) in [
        (206, &[kind][..]),
        (200, &[][..]),
        (200, &[kind, kind][..]),
        (200, &[kind, ("content-range", "bytes 0-8/10")][..]),
        (200, &[("Content-Type", "text/html")][..]),
        (200, &[("content-type", "\u{a0}text/css")][..]),
        (200, &[kind, ("Content-Range", "bytes 0-8/10")][..]),
        (
            200,
            &[("content-type", "text/css; charset=utf-8, text/html")][..],
        ),
    ] {
        let (app, table) = styled(site().page(HERE, "text/html", INLINE).reply(
            THEME,
            status,
            headers,
            HIDDEN.as_bytes(),
        ));
        assert_eq!(table.urls(), [HERE, THEME]);
        assert!(page_text(&app).contains("extra"), "{headers:?}");
    }
}

#[test]
fn disabling_styles_for_an_edit_preserves_gathered_sheets() {
    let html = "<link rel=stylesheet href='/theme.css'><p id=t>click</p>
        <p class=hidden>extra</p><script>
        document.addEventListener('click',()=>{document.getElementById('t').textContent='changed'});
        </script>";
    let (mut app, table) = styled(
        site()
            .page(HERE, "text/html", html)
            .page(THEME, CSS, HIDDEN),
    );
    assert_eq!(page_text(&app).trim(), "click");
    key(&mut app, "F9");
    relaid(&mut app);
    dispatch(&mut app);
    assert!(page_text(&app).contains("extra"));
    key(&mut app, "F9");
    relaid(&mut app);
    assert_eq!(page_text(&app).trim(), "changed");
    assert_eq!(table.urls(), [HERE, THEME]);
}

#[test]
fn appended_after_post_resolves_relative_to_the_answer() {
    let table = Arc::new(
        site()
            .page(
                HERE,
                "text/html",
                "<form method=post action=/dir/result><input id=go type=submit></form>",
            )
            .reply(
                "POST https://example.org/dir/result",
                200,
                HTML,
                br#"
            <p id=t>pending</p><p class=hidden>extra</p>
            <script>document.onclick=()=>{
                const link=document.createElement("link");
                link.rel="stylesheet";link.href="theme.css";
                link.onload=()=>document.getElementById("t").textContent=typeof history;
                document.head.appendChild(link);
            }</script>"#,
            )
            .page("https://example.org/dir/theme.css", CSS, HIDDEN),
    );
    let mut app = app_over(table.clone());
    app.script = true;
    app.open(HERE);
    settle(&mut app);
    let at = on_control(&app, by_id(&app, "go"));
    app.mouse(PointerPhase::Press, at, false);
    app.mouse(PointerPhase::Release, at, false);
    settle(&mut app);
    relaid(&mut app);
    assert!(app.current.posted.is_some());
    dispatch(&mut app);
    finish_sheets(&mut app);
    assert_eq!(page_text(&app).trim(), "undefined", "{:?}", table.urls());
}

#[test]
fn appended_link_after_an_inline_import_ignores_only_the_import() {
    let html = r#"<p id=t>pending</p><p class=hidden>extra</p><script>
        document.onclick=()=>{
            const style=document.createElement("style");
            style.textContent="@import 'ignored.css'; #t{width:47px}";
            document.head.appendChild(style);
            document.onclick=()=>{
                const link=document.createElement("link");
                link.rel="stylesheet";link.href="/theme.css";
                link.onload=()=>document.getElementById("t").textContent=document.getElementById("t").offsetWidth;
                document.head.appendChild(link);
            };
        }
        </script>"#;
    let (mut app, table) = styled(
        site()
            .page(HERE, "text/html", html)
            .page(THEME, CSS, HIDDEN),
    );
    dispatch(&mut app);
    finish_sheets(&mut app);
    dispatch(&mut app);
    finish_sheets(&mut app);
    assert_eq!(table.urls(), [HERE, THEME]);
    assert_eq!(page_text(&app).trim(), "47");
}

#[test]
fn appended_links_past_the_fetch_limit_also_settle() {
    let count = td_page::gather::MAX_SHEET_FETCHES + 2;
    let html = format!(
        r#"<p id=t>pending</p><script>
        document.onclick=()=>{{
            let refused=0;
            for(let i=0;i<{count};i++){{
                const link=document.createElement("link");
                link.rel="stylesheet";link.href="data:text/css,fail";
                link.onerror=()=>document.getElementById("t").textContent=++refused;
                document.head.appendChild(link);
            }}
        }}
        </script>"#
    );
    let (mut app, table) = styled(site().page(HERE, "text/html", &html));
    dispatch(&mut app);
    finish_sheets(&mut app);
    assert_eq!(table.urls(), [HERE]);
    assert_eq!(page_text(&app).trim(), count.to_string());
}

#[test]
fn appended_sheet_keeps_startup_css_and_resolves_its_load_handler() {
    let html = r#"<body><link rel=stylesheet href='/theme.css'><p id=t>pending</p><p id=probe></p>
        <p class=hidden>extra</p><p class=late>late</p><p class=inner>imported</p>
        <script>
        document.addEventListener("click",()=>{
            const link=document.createElement("link");
            link.rel="stylesheet";
            link.href="https://assets.example.org/app.css";
            link.crossOrigin="anonymous";
            link.onload=()=>document.getElementById("t").textContent=
                document.getElementById("t").offsetWidth+"/"+document.getElementById("probe").offsetWidth;
            link.onerror=()=>document.getElementById("t").textContent="failed";
            document.head.appendChild(link);
        });
        </script>"#;
    let asset = "https://assets.example.org/app.css";
    let imported = "https://assets.example.org/site/more.css";
    let (mut app, table) = styled(
        site()
            .page(HERE, "text/html", html)
            .page(THEME, CSS, ".hidden{display:none}#t{width:113px}")
            .reply(
                asset,
                200,
                &[("content-type", CSS), ("access-control-allow-origin", "*")],
                b"@import 'site/more.css';.late{display:none}#t{width:219px}",
            )
            .reply(
                imported,
                200,
                &[("content-type", CSS), ("access-control-allow-origin", "*")],
                b".inner{display:none}#probe{width:71px}",
            ),
    );
    assert!(!page_text(&app).contains("extra"));
    dispatch(&mut app);
    finish_sheets(&mut app);
    assert_eq!(table.urls(), [HERE, THEME, asset, imported]);
    assert_eq!(page_text(&app).trim(), "113/71");
}

fn finish_sheets(app: &mut App) {
    let deadline = Instant::now() + WAIT;
    while app.timer_wait().is_some()
        || app.current.task.is_some()
        || app.current.relayout.is_some()
        || app.current.again
    {
        assert!(Instant::now() < deadline, "stylesheet did not settle");
        app.schedule_timer();
        app.poll(0);
        std::thread::yield_now();
    }
}

#[test]
fn appended_links_require_permission_on_each_hop_and_an_explicit_foreign_grant() {
    const AWAY: &str = "https://assets.example.org/style.css";
    for (destination, cors, policy, allowed, redirect, expected) in [
        (THEME, false, "style-src 'self'", true, false, 2),
        (THEME, false, "style-src 'none'", false, false, 1),
        (THEME, true, "style-src 'self'", false, true, 2),
        (THEME, false, "style-src https:", false, true, 2),
        (AWAY, false, "style-src https:", false, false, 1),
        (AWAY, true, "style-src https:", false, false, 2),
        (
            "data:text/css,.hidden%7Bdisplay:none%7D",
            false,
            "style-src data:",
            false,
            false,
            1,
        ),
        (
            "http://example.org/theme.css",
            false,
            "style-src http:",
            false,
            false,
            1,
        ),
    ] {
        let html = format!(
            r#"<p id=t>pending</p><p class=hidden>extra</p>
        <script>document.onclick=()=>{{
            const link=document.createElement("link");
            link.rel="stylesheet";link.href="{destination}";
            if({cors})link.crossOrigin="anonymous";
            link.onerror=()=>document.getElementById("t").textContent="failed";
            link.onload=()=>document.getElementById("t").textContent="ready";
            document.head.appendChild(link);
        }};</script>"#
        );
        let server = site()
            .reply(
                HERE,
                200,
                &[HTML[0], ("content-security-policy", policy)],
                html.as_bytes(),
            )
            .page(AWAY, CSS, HIDDEN);
        let server = if redirect {
            server.redirect(THEME, AWAY)
        } else {
            server.page(THEME, CSS, HIDDEN)
        };
        let (mut app, table) = styled(server);
        dispatch(&mut app);
        finish_sheets(&mut app);
        assert_eq!(
            table.urls().len(),
            expected,
            "{destination} {cors} {policy} {redirect} {:?}",
            table.urls()
        );
        let text = page_text(&app);
        assert_eq!(text.contains("extra"), !allowed, "{text}");
        assert!(
            text.contains(if allowed { "ready" } else { "failed" }),
            "{destination} {policy}: {text}"
        );
    }
}

#[test]
fn added_sheets_settle_in_order_and_preserve_styles_across_f9() {
    let html = r#"<p id=t>click</p><p class=hidden>extra</p><script>
        document.onclick=()=>{
            for(const path of ["/theme.css","/later.css"]){
                const link=document.createElement("link");
                link.rel="stylesheet";link.href=path;
                link.onload=()=>document.getElementById("t").textContent+=path;
                document.head.appendChild(link);
            }
        };
        </script>"#;
    let second = "https://example.org/later.css";
    let (mut app, table) = styled(
        site()
            .page(HERE, "text/html", html)
            .page(THEME, CSS, ".hidden{display:block}")
            .page(second, CSS, HIDDEN),
    );
    key(&mut app, "F9");
    relaid(&mut app);
    dispatch(&mut app);
    finish_sheets(&mut app);
    assert!(page_text(&app).contains("extra"));
    key(&mut app, "F9");
    relaid(&mut app);
    assert_eq!(table.urls(), [HERE, THEME, second]);
    assert_eq!(page_text(&app).trim(), "click/theme.css/later.css");
}

#[test]
fn stopped_or_removed_sheet_does_not_follow_redirects_or_publish_a_result() {
    let html = r#"<p id=t>click</p><script>
        let link;document.onclick=()=>{
            if(link){link.remove();return}
            link=document.createElement("link"); link.rel="stylesheet"; link.href="/theme.css";
            link.onerror=link.onload=()=>document.getElementById("t").textContent="event";
            document.head.appendChild(link);
        };
        </script>"#;
    for stop in [true, false] {
        let (gate, release) = gate(
            site()
                .page(HERE, "text/html", html)
                .redirect(THEME, "/late.css"),
            &[THEME],
        );
        let mut app = app_over(gate.clone());
        app.script = true;
        app.open(HERE);
        settle(&mut app);
        relaid(&mut app);
        dispatch(&mut app);
        app.schedule_timer();
        asked(&mut app, &gate, THEME);
        if stop {
            key(&mut app, "Escape");
        } else {
            dispatch(&mut app);
        }
        release.send(()).unwrap();
        slots_free(&app);
        finish_sheets(&mut app);
        assert_eq!(page_text(&app).trim(), "click");
        assert!(!started(&gate).iter().any(|url| url.ends_with("/late.css")));
    }
}
