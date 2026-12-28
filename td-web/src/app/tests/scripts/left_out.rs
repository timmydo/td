//! What a page's scripts lost is said, by count in the status row and by
//! reason in the site information.
use super::*;

const CSP: &str = "content-security-policy";
const JS: (&str, &str) = ("content-type", "text/javascript");

/// Scripts on, in a site's own engine as in every real build.
fn isolated(mut app: App) -> App {
    app.storage.isolate(app.renderer.budget());
    app.script = true;
    app
}

/// Scripts on, in this process.
fn local(mut app: App) -> App {
    app.script = true;
    app
}

const ENGINES: [fn(App) -> App; 2] = [local, isolated];

fn load(table: Table) -> App {
    let mut app = isolated(app_over(Arc::new(table)));
    app.open(HERE);
    settled(&mut app);
    app
}

/// Async scripts load once the page is shown, one after the other: a
/// task takes one to the page and brings the next.
fn settled(app: &mut App) {
    settle(app);
    wait(app, |app| {
        let script = app.current.doc.script.as_ref();
        app.current.task.is_none() && script.is_none_or(|script| script.request.is_none())
    });
}

fn panel(app: &mut App) -> String {
    key(app, "C-i");
    let text = framed_text(app);
    key(app, "Escape");
    text
}

#[test]
fn a_module_loader_reaches_insertion_and_gets_an_error_for_the_missing_file() {
    let html = r#"<link rel="modulepreload" href="https://cdn.test/app.js">
        <body><p id="progress">waiting</p><noscript>Enable JavaScript</noscript>
        <script nonce="YQ==">
        const links=document.getElementsByTagName("link");
        performance.mark("loading");
        const element=document.createElement("script");
        element.type="module";
        element.setAttribute("async","");
        element.src=links[0].getAttribute("href");
        const progress=document.getElementById("progress");
        element.onerror=()=>progress.textContent+=" failed";
        document.head.appendChild(element);
        progress.textContent="inserted";
        </script>"#;
    let headers = [HTML[0], (CSP, "script-src 'nonce-YQ==' https://cdn.test")];
    let (off, _) = visit(false, 200, &headers, html);
    assert!(page_text(&off).contains("Enable JavaScript"));
    drop(off);

    let table = Arc::new(site().reply(HERE, 200, &headers, html.as_bytes()));
    let mut app = isolated(app_over(table.clone()));
    app.open(HERE);
    settled(&mut app);
    let text = page_text(&app);
    assert!(text.contains("inserted"), "{text}");
    assert!(!text.contains("Enable JavaScript"), "{text}");
    wait(&mut app, |app| page_text(app).contains("inserted failed"));
    let status = app.status_text().to_string();
    assert!(
        status.contains("1 script from other sites not run"),
        "{status}"
    );
    let text = panel(&mut app);
    assert!(text.contains("cdn.test"), "{text}");
    assert_eq!(table.urls(), [HERE]);
}

#[test]
fn a_created_script_is_reported_under_its_upgraded_origin() {
    let html = b"<body>page<script>
        const s=document.createElement('script');
        s.src='http://example.org/main.js';
        document.body.append(s);
        </script>";
    let headers = [HTML[0], (CSP, "upgrade-insecure-requests")];
    let mut app = load(site().reply(HERE, 200, &headers, html));
    let text = panel(&mut app);
    assert!(text.contains("1 did not load or run"), "{text}");
}

#[test]
fn another_sites_scripts_are_counted_and_their_hosts_named() {
    let html = "<script src=https://cdn.test/a.js></script>
        <script src=https://cdn.test/b.js></script>
        <script async src=https://tags.test/c.js></script>
        <script type=module src=https://mod.test/d.js></script><p>shown</p>";
    let mut app = load(site().page(HERE, "text/html", html));
    assert!(page_text(&app).contains("shown"));
    let status = app.status_text().to_string();
    assert!(
        status.contains("4 scripts from other sites not run (Ctrl+I)"),
        "{status}"
    );
    let text = panel(&mut app);
    for line in ["4 from other sites:", "cdn.test", "tags.test", "mod.test"] {
        assert!(text.contains(line), "{line}: {text}");
    }
}

#[test]
fn a_page_whose_rules_are_not_known_says_so_only_when_it_has_a_script() {
    for (html, said) in [("<script>1</script><p>shown", true), ("<p>shown", false)] {
        let headers = [HTML[0], (CSP, "require-trusted-types-for 'script'")];
        let mut app = load(site().reply(HERE, 200, &headers, html.as_bytes()));
        assert!(app.current.doc.script.is_none());
        assert!(page_text(&app).contains("shown"));
        let status = app.status_text().to_string();
        assert_eq!(status.contains("no script runs"), said, "{status}");
        assert_eq!(panel(&mut app).contains("No script runs"), said);
    }
}

#[test]
fn each_loss_after_the_request_has_its_reason_and_is_told_once() {
    let one = "https://example.org/one.js";
    let two = "https://example.org/two.js";
    let good = Table::default().reply(two, 200, &[JS], b"1");
    let page = |html: &str, table: Table| table.page(HERE, "text/html", html);
    let run = "<script src=/one.js></script><script src=/two.js></script>";
    let module = "<script type=module src=/one.js></script><script>1</script>";
    let deferred = "<script async src=/one.js></script><script>1</script>";
    for html in [run, module, deferred] {
        for (table, part, line) in [
            (Table::default(), "1 script not run", "1 did not load"),
            (
                Table::default().reply(one, 200, &[("content-type", "text/html")], b"1"),
                "1 script not run",
                "1 did not load",
            ),
            (
                Table::default().redirect(one, "https://cdn.test/x.js"),
                "1 script from other sites not run",
                "1 from other sites",
            ),
        ] {
            let table = table.reply(two, 200, &[JS], b"1");
            let mut app = load(page(html, table));
            let status = app.status_text().to_string();
            assert!(status.contains(part), "{html}: {status}");
            let text = panel(&mut app);
            assert!(text.contains(line), "{html}: {text}");
        }
    }
    // A module that lacks an import does not run either.
    let table = page(module, good).reply(one, 200, &[JS], b"import '/three.js'");
    let app = load(table);
    let status = app.status_text().to_string();
    assert!(status.contains("1 script not run"), "{status}");
}

#[test]
fn a_file_of_the_pages_own_host_without_https_is_no_other_site() {
    let html = "<script src=http://example.org/one.js></script>
        <script type=module src=http://example.org/one.js></script>
        <script async src=http://example.org/one.js></script>
        <script charset=utf-8 src=http://example.org/one.js></script>
        <script src=/two.js></script><script>1</script>";
    let two = "https://example.org/two.js";
    let table = Table::default().redirect(two, "http://example.org/one.js");
    let mut app = load(table.page(HERE, "text/html", html));
    let status = app.status_text().to_string();
    assert!(status.contains("5 scripts not run (Ctrl+I)"), "{status}");
    let text = panel(&mut app);
    assert!(
        text.contains("5 separate files, page or file not over https"),
        "{text}"
    );
    assert!(!text.contains("other sites"), "{text}");
}

#[test]
fn a_redirect_that_leads_nowhere_did_not_load() {
    let one = "https://example.org/one.js";
    let html = "<script src=/one.js></script><script>1</script>";
    for to in [one, "ftp://example.org/x.js"] {
        let table = Table::default().redirect(one, to);
        let mut app = load(table.page(HERE, "text/html", html));
        let text = panel(&mut app);
        assert!(text.contains("1 did not load"), "{to}: {text}");
        assert!(!text.contains("other sites"), "{to}: {text}");
    }
}

#[test]
fn each_element_that_names_one_module_has_its_reason() {
    let one = "https://example.org/one.js";
    let still = "<script type=module src=/one.js></script>";
    let late = "<script type=module async src=/one.js></script>";
    for pair in [[still, still], [still, late], [late, late]] {
        let html = format!("{}<script>1</script>", pair.concat());
        let table = Arc::new(site().page(HERE, "text/html", &html));
        let mut app = isolated(blocking_app(&table, "||example.org/one.js$script\n"));
        app.open(HERE);
        settled(&mut app);
        let status = app.status_text().to_string();
        assert!(status.contains("1 request blocked"), "{html}: {status}");
        assert!(!status.contains("not run"), "{html}: {status}");

        let table = Table::default().redirect(one, "https://cdn.test/x.js");
        let mut app = load(table.page(HERE, "text/html", &html));
        let said = "2 scripts from other sites not run";
        settled(&mut app);
        let status = app.status_text().to_string();
        assert!(status.contains(said), "{html}: {status}");
    }
}

#[test]
fn a_module_in_the_page_that_lacks_an_import_does_not_run() {
    for kind in ["type=module", "type=module async"] {
        let html = format!("<script {kind}>import '/gone.js'</script><script>1</script>");
        let app = load(Table::default().page(HERE, "text/html", &html));
        let status = app.status_text().to_string();
        assert!(status.contains("1 script not run"), "{kind}: {status}");
    }
}

#[test]
fn a_blocked_script_is_said_as_blocked_alone() {
    let html = "<script src=/one.js></script><script>1</script>";
    let table = Arc::new(site().page(HERE, "text/html", html));
    let mut app = isolated(blocking_app(&table, "||example.org/one.js$script\n"));
    app.open(HERE);
    settle(&mut app);
    let status = app.status_text().to_string();
    assert!(status.contains("1 request blocked"), "{status}");
    assert!(!status.contains("not run"), "{status}");
}

#[test]
fn the_page_own_policy_and_the_count_are_told_in_the_panel() {
    let mut html = String::from("<script>1</script>");
    for at in 0..34 {
        html.push_str(&format!("<script src=/{at}.js></script>"));
    }
    let mut table = Table::default().reply(
        HERE,
        200,
        &[HTML[0], (CSP, "script-src 'self'")],
        html.as_bytes(),
    );
    for at in 0..34 {
        table = table.reply(&format!("https://example.org/{at}.js"), 200, &[JS], b"1");
    }
    let mut app = load(table);
    let status = app.status_text().to_string();
    assert!(status.contains("2 scripts not run (Ctrl+I)"), "{status}");
    let text = panel(&mut app);
    assert!(
        text.contains("1 not allowed by the page's own policy"),
        "{text}"
    );
    assert!(
        text.contains("2 past the 32 script files of a page"),
        "{text}"
    );
}

/// The four ways an element can need `/dep.js`, and one that runs.
fn importing(import: &str) -> Vec<(String, Table)> {
    let one = "https://example.org/one.js";
    let mut all = Vec::new();
    for kind in ["type=module", "type=module async"] {
        for (html, body) in [
            (
                format!("<script {kind}>{import}</script><script>1</script>"),
                "",
            ),
            (
                format!("<script {kind} src=/one.js></script><script>1</script>"),
                import,
            ),
        ] {
            let table = Table::default().page(HERE, "text/html", &html).reply(
                one,
                200,
                &[JS],
                body.as_bytes(),
            );
            all.push((html, table));
        }
    }
    all
}

#[test]
fn a_module_that_lacks_an_import_has_the_reason_of_the_import() {
    let dep = "https://example.org/dep.js";
    for (import, to, status, line) in [
        (
            "import 'https://cdn.test/x.js'",
            None,
            "1 script from other sites not run",
            "cdn.test",
        ),
        (
            "import 'http://example.org/x.js'",
            None,
            "1 script not run",
            "1 separate files, page or file not over https",
        ),
        (
            "import '/dep.js'",
            Some("https://cdn.test/x.js"),
            "1 script from other sites not run",
            "cdn.test",
        ),
        (
            "import '/dep.js'",
            Some("http://example.org/x.js"),
            "1 script not run",
            "1 separate files, page or file not over https",
        ),
        // The first of two.
        (
            "import '/gone.js';import 'https://cdn.test/x.js'",
            None,
            "1 script not run",
            "1 did not load",
        ),
    ] {
        for (html, table) in importing(import) {
            let table = match to {
                Some(to) => table.redirect(dep, to),
                None => table,
            };
            let mut app = load(table);
            let said = app.status_text().to_string();
            assert!(said.contains(status), "{import} {html}: {said}");
            let text = panel(&mut app);
            assert!(text.contains(line), "{import} {html}: {text}");
        }
    }
}

#[test]
fn a_module_whose_import_is_blocked_is_said_as_blocked_alone() {
    for (html, table) in importing("import '/dep.js'") {
        let mut app = isolated(blocking_app(
            &Arc::new(table),
            "||example.org/dep.js$script\n",
        ));
        app.open(HERE);
        settled(&mut app);
        let status = app.status_text().to_string();
        assert!(status.contains("1 request blocked"), "{html}: {status}");
        assert!(!status.contains("not run"), "{html}: {status}");
    }
}

#[test]
fn a_module_whose_import_the_page_forbids_is_no_loss() {
    for kind in ["type=module", "type=module async"] {
        let html = format!("<script {kind}>import '/dep.js'</script><script>1</script>");
        let headers = [HTML[0], (CSP, "script-src 'unsafe-inline'")];
        let mut app = load(Table::default().reply(HERE, 200, &headers, html.as_bytes()));
        let status = app.status_text().to_string();
        assert!(!status.contains("not run"), "{kind}: {status}");
        let text = panel(&mut app);
        assert!(text.contains("1 not allowed by the page's own"), "{text}");
    }
}

#[test]
fn a_script_past_the_count_and_one_that_did_not_load_are_told_apart() {
    for (kind, files, line) in [
        // Its import is the 33rd file, or the 32nd, which is not there.
        ("type=module", 31, "1 past the 32 script files"),
        ("type=module async", 31, "1 past the 32 script files"),
        ("type=module", 30, "1 did not load"),
        ("type=module async", 30, "1 did not load"),
    ] {
        let mut html = format!("<script {kind} src=/one.js></script>");
        let one = "https://example.org/one.js";
        let mut table = Table::default().reply(one, 200, &[JS], b"import '/dep.js'");
        for at in 0..files {
            html.push_str(&format!("<script src=/{at}.js></script>"));
            table = table.reply(&format!("https://example.org/{at}.js"), 200, &[JS], b"1");
        }
        let mut app = load(table.page(HERE, "text/html", &html));
        let text = panel(&mut app);
        assert!(text.contains(line), "{kind} {files}: {text}");
        assert_eq!(
            text.matches("script files").count(),
            usize::from(files == 31)
        );
    }
}

#[test]
fn another_site_is_told_as_that_over_http_and_with_a_fragment_too() {
    let one = "https://example.org/one.js";
    for kind in ["", "async", "type=module", "type=module async"] {
        for (src, to) in [
            ("/one.js", "http://cdn.test/x.js"),
            ("https://cdn.test/x.js#a", ""),
            ("http://cdn.test/x.js", ""),
        ] {
            let html = format!("<script {kind} src={src}></script><script>1</script>");
            let table = Table::default().page(HERE, "text/html", &html);
            let mut app = load(table.redirect(one, to));
            let text = panel(&mut app);
            assert!(text.contains("1 from other sites:"), "{html}: {text}");
            assert!(text.contains("cdn.test"), "{html}: {text}");
        }
    }
}

#[test]
fn whichever_way_a_page_goes_what_did_not_run_is_counted() {
    const FAILED: &str = "1 did not load or run";
    let one = "<script>1</script>";
    let many = "<script async src=/a.js></script>".repeat(129);
    let https = "https://example.org/";
    let late = "https://late.example/";
    let plain = "http://example.org/";
    for (at, html, count, line) in [
        // The time runs out: the page is shown without any of them.
        (
            late,
            format!("{one}<script type=module>import '/a.js'</script>"),
            2,
            "2 did not come within 30 seconds",
        ),
        (
            late,
            format!("{one}<script type=module src=/a.js></script>"),
            2,
            "2 did not come within 30 seconds",
        ),
        (
            late,
            format!("{one}<script src=/a.js></script>"),
            2,
            "2 did not come within 30 seconds",
        ),
        // One needs more memory than the page has for script.
        (
            https,
            format!("{one}<script>let a=[];for(;;)a.push({{a}})</script>"),
            2,
            "2 did not load or run",
        ),
        // More than a page can queue.
        (
            https,
            format!("{one}{many}"),
            130,
            "130 did not load or run",
        ),
        // None is given what a module of a page over http imports.
        (
            plain,
            format!("{one}<script type=module>import '/a.js'</script>"),
            1,
            "1 separate files, page or file not over https",
        ),
        (
            plain,
            format!("{one}<script type=module>import 'https://cdn.test/a.js'</script>"),
            1,
            "1 separate files, page or file not over https",
        ),
        // Text that does not compile.
        (https, format!("{one}<script>)</script>"), 1, FAILED),
        (
            plain,
            format!("{one}<script type=module>)</script>"),
            1,
            FAILED,
        ),
    ] {
        for engine in ENGINES {
            let table = Table::default().page(at, "text/html", &html);
            let mut app = engine(app_over(Arc::new(table)));
            app.open(at);
            settled(&mut app);
            let status = app.status_text().to_string();
            let scripts = if count == 1 { "script" } else { "scripts" };
            let part = format!("{count} {scripts} not run (Ctrl+I)");
            assert!(status.contains(&part), "{at} {html:.200}: {status}");
            let text = panel(&mut app);
            assert!(text.contains(line), "{at} {html:.200}: {text}");
        }
    }
}

#[test]
fn a_script_still_to_come_counts_once_the_page_is_stopped() {
    let html = "<script async src=/a.js></script><script>1</script>";
    for engine in ENGINES {
        let table = Table::default().page(HERE, "text/html", html);
        let (gate, held) = gate(table, &["https://example.org/a.js"]);
        let mut app = engine(app_over(gate.clone()));
        app.open(HERE);
        wait(&mut app, |_| out(&gate) == 2);
        assert!(!app.status_text().contains("not run"));
        app.stop_script();
        wait(&mut app, |app| {
            app.status_text().contains("1 script not run (Ctrl+I)")
        });
        drop(held);
    }
}

#[test]
fn the_panel_asks_for_a_larger_window_only_where_that_shows_more() {
    use crate::left_out::Reason;
    let long = format!(
        "https://{}example.org/",
        format!("{}.", "a".repeat(60)).repeat(3)
    );
    for (at, height, cut) in [
        (HERE, 600, None),
        (HERE, 400, Some("and more; enlarge the window")),
        (&long, 600, Some("and more")),
    ] {
        let html = "<script>)</script>".repeat(20);
        let table = Table::default().page(at, "text/html", &html);
        let mut app = isolated(app_over(Arc::new(table)));
        app.open(at);
        settled(&mut app);
        app.surface = Surface::new(800, height, Scale::new(1).unwrap()).unwrap();
        let scripts = app.current.tally.as_ref().unwrap().scripts();
        for host in ["a", "b", "c", "d"] {
            let site = format!("https://{host}.test");
            scripts.add(Reason::Site, 1, Some(&site), &app.window_budget);
        }
        for why in [
            Reason::Policy,
            Reason::Insecure,
            Reason::Form,
            Reason::Late,
            Reason::Many,
        ] {
            scripts.add(why, 1, None, &app.window_budget);
        }
        let text = panel(&mut app);
        assert!(
            text.contains("4 from other sites, such as:"),
            "{at}: {text}"
        );
        let end = "1 past the 32 script files of a page";
        assert_eq!(text.contains(end), cut.is_none(), "{at} {height}: {text}");
        assert_eq!(text.contains("and more"), cut.is_some(), "{at}: {text}");
        let enlarge = cut.is_some_and(|cut| cut.contains("enlarge"));
        assert_eq!(text.contains("enlarge"), enlarge, "{at} {height}: {text}");
    }
}
