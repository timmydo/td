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
