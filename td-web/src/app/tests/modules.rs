//! The script queue gathers static modules only on the page's HTTPS origin.
use super::*;

const PAGE: &str = "https://example.org/demo?v=2";
const HOME: &str = "https://other.example/";
const MODULE: &str = r#"<p id=x>fallback</p><script type=module>
    const el=document.getElementById('x');
    el.textContent='ran';
</script>"#;

#[test]
fn modules_interleave_with_classics_at_the_final_document_url() {
    let markup = r#"<base href='https://other.example/'><p id=x>start</p>
    <script>const x=document.getElementById('x');x.textContent='a'</script>
    <script type=module>
        if(this!==undefined || import.meta.url!=='https://example.org/demo?v=2')throw 1;
        export const privateName=await Promise.resolve('b');
        x.textContent+=privateName;
    </script>
    <script src='https://example.org/step.js'></script>
    <script type=module>
        const privateName='d';
        x.textContent+=privateName;
        x.addEventListener('click',()=>x.textContent+='!');
    </script>
    <script>if(typeof privateName==='undefined') x.textContent+='e'</script>"#;
    let table = Arc::new(
        Table::default()
            .redirect(HOME, PAGE)
            .page(PAGE, "text/html", markup)
            .page(
                "https://example.org/step.js",
                "text/javascript",
                "x.textContent+='c'",
            ),
    );
    let mut app = app_over(table.clone());
    app.script = true;
    app.open("https://other.example/#fragment");
    settle(&mut app);
    relaid(&mut app);
    assert_eq!(page_text(&app).trim(), "abcde");
    assert_eq!(table.urls(), [HOME, PAGE, "https://example.org/step.js"]);
    app.click_at(point(&app, 0, 1), 5000);
    wait(&mut app, |app| app.current.task.is_none());
    assert_eq!(page_text(&app).trim(), "abcde!");
}

#[test]
fn missing_static_dependencies_and_dynamic_imports_do_not_execute() {
    let markup = r#"<p id=x>.</p>
        <script type=module src=/external.js>document.getElementById('x').textContent+='fallback'</script>
        <script type=module>import './missing.js';document.getElementById('x').textContent+='linked'</script>
        <script type=module>
            const x=document.getElementById('x');
            try {await import('./other.js')} catch {x.textContent+='i'}
            try {eval('throw 3')} catch(e) {if(e instanceof EvalError)x.textContent+='e'}
        </script>
        <script>document.getElementById('x').textContent+='!'</script>"#;
    let table = Arc::new(Table::default().page(PAGE, "text/html", markup));
    let mut app = app_over(table.clone());
    app.script = true;
    app.open(PAGE);
    settle(&mut app);
    wait(&mut app, |app| {
        app.current.task.is_none()
            && app
                .current
                .doc
                .script
                .as_ref()
                .is_none_or(|s| s.request.is_none())
    });
    let mut urls = table.urls();
    urls.sort();
    assert_eq!(
        urls,
        [
            PAGE,
            "https://example.org/external.js",
            "https://example.org/missing.js",
            "https://example.org/other.js",
        ]
    );
    assert_eq!(page_text(&app).trim(), ".!ie");
}

#[test]
fn module_admission_requires_the_ordinary_script_policy() {
    let content = ("content-type", "text/html");
    let csp = ("content-security-policy", "script-src 'none'");
    for (enabled, status, headers, suffix) in [
        (false, 200, &[content][..], ""),
        (true, 206, &[content], ""),
        (true, 200, &[content, csp], ""),
        (
            true,
            200,
            &[content],
            "<meta http-equiv=content-security-policy>",
        ),
    ] {
        let html = format!("{MODULE}<script type=module src=/main.js></script><script type=module>import '/dep.js';</script>{suffix}");
        let table = Arc::new(Table::default().reply(PAGE, status, headers, html.as_bytes()));
        let mut app = app_over(table.clone());
        app.script = enabled;
        app.open(PAGE);
        settle(&mut app);
        assert!(app.current.doc.script.is_none());
        assert_eq!(page_text(&app).trim(), "fallback");
        assert_eq!(table.urls(), [PAGE]);
    }
}

#[test]
fn inline_module_on_http_has_no_fetch_grant() {
    let url = "http://example.org/app";
    let markup = r#"<p id=x>.</p>
        <script type=module src='/main.js'></script>
        <script type=module>import 'https://example.org/lib.js';</script>
        <script type=module>
        const x=document.getElementById('x');
        x.textContent=typeof fetch;
        try {await import('https://example.org/lib.js')} catch {x.textContent+='-denied'}
    </script>"#;
    let table = Arc::new(Table::default().page(url, "text/html", markup));
    let mut app = app_over(table.clone());
    app.script = true;
    app.open(url);
    settle(&mut app);
    assert_eq!(page_text(&app).trim(), "undefined-denied");
    assert_eq!(table.urls(), [url]);
}

#[test]
fn redirected_entry_uses_its_final_url_and_shares_dependencies_with_inline_modules() {
    const ENTRY: &str = "https://example.org/assets/main.js";
    const FINAL: &str = "https://example.org/v2/app.js?rev=4";
    const LIB: &str = "https://example.org/v2/lib.js";
    let markup = r#"<base href='/assets/'><p id=t>.</p>
        <script>globalThis.count=0;const t=document.getElementById('t')</script>
        <script type=module src='main.js'></script>
        <script type=module>
            import { value } from '../v2/./lib.js';
            t.textContent+='|'+value+'|'+count;
        </script>"#;
    let table = Arc::new(
        Table::default()
            .reply(
                PAGE,
                200,
                &[
                    ("content-type", "text/html; charset=windows-1252"),
                    ("set-cookie", "k=v; Secure; HttpOnly"),
                ],
                markup.as_bytes(),
            )
            .redirect(ENTRY, "/v2/app.js?rev=4#section")
            .page(
                FINAL,
                "text/javascript",
                "import { value, inc } from './lib.js'; inc();t.textContent=import.meta.url+'|'+value;",
            )
            .page(
                LIB,
                "application/javascript",
                "\u{feff}count++; export let value='mûre'; export function inc(){value+='!'}",
            ),
    );
    let mut app = app_over(table.clone());
    app.script = true;
    app.open(PAGE);
    settle(&mut app);
    assert_eq!(page_text(&app).trim(), format!("{FINAL}|mûre!|mûre!|1"));
    let mut urls = table.urls();
    urls.sort();
    assert_eq!(urls, [ENTRY, PAGE, FINAL, LIB]);
    assert!(table
        .sent()
        .iter()
        .skip(1)
        .all(|(_, cookie)| cookie == "k=v"));
    let requests = asks(&table, "");
    let deadline = requests[1].1.deadline.unwrap();
    assert!(requests
        .iter()
        .skip(1)
        .all(|(_, a)| a.public && a.limit == 4 << 20 && a.deadline.is_some()));
    assert_eq!(requests[2].1.deadline, Some(deadline));
    assert!(requests[3].1.deadline.unwrap() > deadline);
    assert_eq!(app.slots.out(), 0);
}

#[test]
fn static_import_uses_the_document_base_and_refuses_bare_specifiers() {
    const LIB: &str = "https://example.org/shared/lib.js";
    let markup = r#"<p id=t>.</p><base href="/shared/">
      <script type=module>import 'lib.js';document.getElementById("t").textContent+='bare'</script>
      <script type=module>
        import { text } from './lib.js';
        document.getElementById('t').textContent+=text;
      </script>"#;
    let table = Arc::new(
        Table::default()
            .page(PAGE, "text/html; charset=windows-1252", markup)
            .page(LIB, "text/javascript", "export const text='français';"),
    );
    let mut app = app_over(table.clone());
    app.script = true;
    app.open(PAGE);
    settle(&mut app);
    assert_eq!(table.urls(), [PAGE, LIB]);
    assert_eq!(page_text(&app).trim(), ".français");
}

#[test]
fn an_invalid_base_is_none_and_a_foreign_one_limits_modules() {
    const ENTRY: &str = "https://example.org/absolute.js";
    const LIB: &str = "https://example.org/lib.js";
    for (base, expected) in [
        ("javascript:", ".inlineEL"),
        ("https://other.example/", ".inlineEL"),
    ] {
        let markup = format!(
            r#"<base href="{base}"><p id=x>.</p>
            <script>const x=document.getElementById('x');</script>
            <script type=module>x.textContent+='inline';</script>
            <script type=module src="relative.js"></script>
            <script type=module>import './other.js';x.textContent+='relative';</script>
            <script type=module src="{ENTRY}"></script>
            <script type=module>import {{ value }} from '{LIB}';x.textContent+=value;</script>"#
        );
        let table = Arc::new(
            Table::default()
                .page(PAGE, "text/html", &markup)
                .page(ENTRY, "text/javascript", "x.textContent+='E'")
                .page(LIB, "text/javascript", "export const value='L'"),
        );
        let mut app = app_over(table.clone());
        app.script = true;
        app.open(PAGE);
        settle(&mut app);
        assert_eq!(page_text(&app).trim(), expected);
        if base == "javascript:" {
            // The page's own address is the base then.
            let near = |name| format!("https://example.org/{name}");
            let own = [near("relative.js"), near("other.js")];
            assert!(own.iter().all(|url| table.urls().contains(url)));
        } else {
            assert_eq!(table.urls(), [PAGE, ENTRY, LIB]);
        }
    }
}

#[test]
fn every_module_request_and_redirect_passes_script_policy() {
    let html = r#"<p id=t>.</p><script>const t=document.getElementById('t')</script>
        <script type=module src='http://example.org/first'></script>
        <script type=module src='https://example.org:444/b'></script>
        <script type=module src=/main.js></script>
        <script type=module>import 'https://user@example.org/a';t.textContent+='userinfo'</script>
        <script type=module>import 'https://other.example/a';t.textContent+='foreign'</script>
        <script type=module>import 'http://example.org/c';t.textContent+='downgrade'</script>
        <script type=module>import 'data:text/javascript,1';t.textContent+='data'</script>
        <script type=module>import '/bad';t.textContent+='blocked'</script>
        <script type=module>import '/hop';t.textContent+='hop'</script>
        <script type=module>import '/duplicate';t.textContent+='duplicate'</script>
        <script type=module>import '/ok';t.textContent+='done'</script>"#;
    let table = Arc::new(
        Table::default()
            .page(PAGE, "text/html", html)
            .page(
                "https://example.org/main.js",
                "text/javascript",
                "import './cross';t.textContent+='main'",
            )
            .redirect("https://example.org/cross", "https://other.example.org/js")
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
                "t.textContent+='ok';",
            ),
    );
    let mut app = blocking_app(&table, "||example.org/bad$script\n");
    app.script = true;
    app.open(PAGE);
    settle(&mut app);
    let mut urls = table.urls();
    urls.sort();
    assert_eq!(
        urls,
        [
            "https://example.org/cross",
            PAGE,
            "https://example.org/duplicate",
            "https://example.org/hop",
            "https://example.org/main.js",
            "https://example.org/ok",
        ]
    );
    assert_eq!(page_text(&app).trim(), ".okdone");
}

#[test]
fn module_imports_require_complete_utf8_javascript() {
    let html = r#"<p id=t>.</p><script>const t=document.getElementById('t')</script>
        <script type=module src=/a></script><script type=module src=/b></script>
        <script type=module>import '/c';t.textContent+='c'</script>
        <script type=module>import '/d';t.textContent+='d'</script>
        <script type=module>import '/e';t.textContent+='e'</script>
        <script type=module>import '/f';t.textContent+='f'</script>
        <script type=module>import '/ok';t.textContent+='!'</script>"#;
    let js = ("content-type", "text/javascript");
    let table = Arc::new(
        Table::default()
            .page(PAGE, "text/html", html)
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
                b"1",
            )
            .reply("https://example.org/d", 200, &[js], b"1//\xff")
            .page(
                "https://example.org/e",
                "text/javascript; charset=windows-1252",
                "1",
            )
            .page("https://example.org/f", "text/plain", "1")
            .page(
                "https://example.org/ok",
                "application/javascript; charset=UTF-8",
                "t.textContent+='ok'",
            ),
    );
    let mut app = app_over(table.clone());
    app.script = true;
    app.open(PAGE);
    settle(&mut app);
    assert_eq!(table.urls().len(), 8);
    assert_eq!(page_text(&app).trim(), ".ok!");
}

#[test]
fn module_fetches_after_many_classics_still_load_dependencies() {
    let scripts = "<script src=/c></script>".repeat(31);
    let markup = format!(
        "<p id=t>.</p>{scripts}<script type=module src=/a></script>
         <script>document.getElementById('t').textContent+='!'</script>"
    );
    let table = Arc::new(
        Table::default()
            .page(PAGE, "text/html", &markup)
            .page("https://example.org/c", "text/javascript", "0")
            .page(
                "https://example.org/a",
                "text/javascript",
                "import '/b';document.getElementById('t').textContent+='a'",
            )
            .page("https://example.org/b", "text/javascript", "0"),
    );
    let mut app = app_over(table.clone());
    app.script = true;
    app.open(PAGE);
    settle(&mut app);
    assert_eq!(table.urls().len(), 34);
    assert_eq!(table.urls().last().unwrap(), "https://example.org/b");
    assert_eq!(page_text(&app).trim(), ".a!");
}

#[test]
fn a_stopped_module_fetch_cannot_advance_or_store_late_cookies() {
    const ENTRY: &str = "https://example.org/entry.js";
    const LIB: &str = "https://example.org/lib.js";
    let table = Table::default()
        .page(
            PAGE,
            "text/html",
            "<script type=module src=/entry.js></script>",
        )
        .page(ENTRY, "text/javascript", "import './lib.js'")
        .reply(
            LIB,
            200,
            &[
                ("content-type", "text/javascript"),
                ("set-cookie", "late=1"),
            ],
            b"import './more.js'",
        )
        .page("https://example.org/next", "text/plain", "next");
    let (gate, release) = gate(table, &[LIB]);
    let mut app = app_over(gate.clone());
    app.script = true;
    app.open(PAGE);
    wait(&mut app, |_| out(&gate) == 3);
    key(&mut app, "Escape");
    assert!(app.loading.is_none());
    release.send(()).unwrap();
    idle(&app);
    slots_free(&app);
    assert_eq!(started(&gate), [PAGE, ENTRY, LIB]);
    typed(&mut app, "example.org/next");
    assert_eq!(gate.table.sent().last().unwrap().1, "");
}

#[test]
fn a_terminated_module_graph_discards_the_queue_and_falls_back_to_markup() {
    let mut app = app_over(Arc::new(Table::default()));
    let grant = app
        .storage
        .grant(
            app.renderer.budget(),
            &mut app.tab,
            &app.cookies,
            app.clock.epoch,
        )
        .unwrap();
    let stopped = Arc::new(AtomicBool::new(false));
    let markup = br#"<title>Fallback</title><p id=x>before</p><noscript>ordinary</noscript>
        <script>document.getElementById('x').textContent='ran'</script>
        <script type=module src=/main.js></script>"#;
    let made = app
        .renderer
        .navigated_as(
            app.renderer.budget(),
            Url::parse(PAGE).unwrap(),
            200,
            (Some("text/html"), None, false, Some(grant)),
            markup.to_vec(),
            app.want(),
            document::Delivery::default(),
            &stopped,
        )
        .unwrap()
        .ok()
        .unwrap();
    let Made::Styles(mut styling) = made else {
        panic!("no graph to gather");
    };
    struct Cancelled;
    impl td_js_web::script::ModuleSource for Cancelled {
        fn resolve(
            &mut self,
            _: Option<&str>,
            _: &str,
            _: bool,
            _: &mut td_alloc::BudgetString,
        ) -> Result<(), td_js_web::script::Loss> {
            panic!("resolved after cancellation")
        }
        fn fetch(
            &mut self,
            _: &str,
            _: &mut td_alloc::BudgetString,
            _: &mut td_alloc::BudgetString,
        ) -> Result<(), td_js_web::script::Loss> {
            panic!("fetched after cancellation")
        }
        fn cancelled(&self) -> bool {
            true
        }
    }
    let (_, prepared, _) = styling.scripts().unwrap();
    assert_eq!(
        prepared.gather_modules(&mut Cancelled),
        Err(td_js::Termination::Cancelled)
    );
    let Some(Made::Document(doc)) = app.renderer.styles(styling, Default::default(), true) else {
        panic!("no fallback");
    };
    assert!(doc.script.is_none());
    app.current.doc = doc;
    let text = page_text(&app);
    assert!(
        text.contains("before") && text.contains("ordinary"),
        "{text}"
    );
}

#[test]
fn the_site_switch_disables_external_entries_and_inline_imports_together() {
    let html = r#"<p id=x>.</p><script type=module src=/entry.js></script>
         <script type=module>import '/shared.js';document.getElementById("x").textContent+='!'</script>"#;
    let table = Arc::new(
        Table::default()
            .page(PAGE, "text/html", html)
            .page(
                "https://example.org/entry.js",
                "text/javascript",
                "import '/shared.js';document.getElementById('x').textContent+='entry'",
            )
            .page(
                "https://example.org/shared.js",
                "text/javascript",
                "document.getElementById('x').textContent+='shared'",
            ),
    );
    let mut app = app_over(table.clone());
    app.script = true;
    app.open(PAGE);
    settle(&mut app);
    assert_eq!(page_text(&app).trim(), ".sharedentry!");
    assert_eq!(table.urls().len(), 3);
    key(&mut app, "C-S-j");
    settle(&mut app);
    assert_eq!(page_text(&app).trim(), ".");
    assert_eq!(table.urls().len(), 4);
    assert_eq!(table.urls().last().unwrap(), PAGE);
}

#[test]
fn oversized_and_fragment_identified_modules_are_refused() {
    let html = r#"<p id=x>.</p>
        <script type=module src="/too-big"></script>
        <script type=module src="/asset.js#one"></script>
        <script type=module>import '/asset.js#two';document.getElementById('x').textContent+='wrong'</script>
        <script>document.getElementById('x').textContent+='!'</script>"#;
    let source = format!(
        "document.getElementById('x').textContent+='long';//{}",
        " ".repeat(4 << 20)
    );
    let table = Arc::new(Table::default().page(PAGE, "text/html", html).page(
        "https://example.org/too-big",
        "text/javascript",
        &source,
    ));
    let mut app = app_over(table.clone());
    app.script = true;
    app.open(PAGE);
    settle(&mut app);
    assert_eq!(page_text(&app).trim(), ".!");
    assert_eq!(table.urls(), [PAGE, "https://example.org/too-big"]);
    assert_eq!(app.slots.out(), 0);
}
