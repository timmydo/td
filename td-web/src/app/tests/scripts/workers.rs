//! Worker source admission, turn scheduling and cancellation.
use super::*;
const SOURCE: &str = "https://example.org/assets/worker.js";
const PAGE: &str = r#"<base href="/assets/"><p id=x>begin</p><script>
const x=document.getElementById('x');
const w=new Worker('worker.js');
w.onmessage=e=>x.textContent=e.data;
w.onerror=()=>x.textContent='error';
w.postMessage(21);
</script>"#;

fn open(table: Table) -> (App, Arc<Table>) {
    let table = Arc::new(table);
    let mut app = app_over(table.clone());
    app.script = true;
    app.open(HERE);
    settle(&mut app);
    (app, table)
}

#[test]
fn shared_address_limit_for_same_origin_worker() {
    let name = format!("{}.js", "w".repeat(6000));
    let worker = format!("https://example.org/assets/{name}");
    let (mut app, table) = open(
        Table::default()
            .page(HERE, "text/html", &PAGE.replace("worker.js", &name))
            .page(
                &worker,
                "text/javascript",
                "onmessage=e=>postMessage(e.data*2)",
            ),
    );
    await_text(&mut app, "42");
    assert_eq!(table.urls().len(), 2);
    assert!(table.urls().contains(&worker));
}

#[test]
fn public_script_get_omits_cookies_and_parent_timers_progress() {
    let (mut app, table) = open(
        site()
            .reply(
                HERE,
                200,
                &[
                    ("content-type", "text/html"),
                    ("set-cookie", "secret=1; Path=/; Secure"),
                ],
                br#"<base href="/assets/"><p id=x>begin</p><script>
            const x=document.getElementById('x');
            const w=new Worker('worker.js');
            let ticked=false;
            w.onmessage=e=>{
                if(e.data==='ready') {
                    setTimeout(()=>{ticked=true;w.postMessage(21)},0);
                } else x.textContent=[e.data,ticked,document.cookie].join('/');
            };
        </script>"#,
            )
            .reply(
                SOURCE,
                200,
                &[
                    ("content-type", "application/javascript"),
                    ("set-cookie", "wrong=1; Path=/; Secure"),
                ],
                br#"postMessage('ready');
            for(let i=0;i<25000;i++){}
            onmessage=e=>{postMessage(e.data*2);close()}"#,
            ),
    );
    await_text(&mut app, "42/true/secret=1");
    assert_eq!(
        table.sent(),
        [(HERE.into(), "".into()), (SOURCE.into(), "".into())]
    );
    assert!(asks(&table, ".js")
        .iter()
        .all(|(_, a)| a.public && a.limit == 128 << 10 && a.deadline.is_some()));
    assert_eq!(app.slots.out(), 0);
}

#[test]
fn no_catalog_on_http_or_with_policy_and_no_cross_origin_requests() {
    let html = r#"<p id=x>start</p><script>document.getElementById('x').textContent=typeof Worker</script>"#;
    let (app, table) = visit(
        true,
        200,
        &[
            ("content-type", "text/html"),
            ("content-security-policy", "script-src 'unsafe-inline'"),
        ],
        html,
    );
    assert_eq!(page_text(&app).trim(), "undefined");
    assert_eq!(table.urls(), [HERE]);
    let with_meta = format!(
        r#"<meta http-equiv=Content-Security-Policy content="script-src 'unsafe-inline'">{html}"#
    );
    let (app, table) = visit(true, 200, HTML, &with_meta);
    assert_eq!(page_text(&app).trim(), "undefined");
    assert_eq!(table.urls(), [HERE]);
    let (app, table) = visit(
        true,
        200,
        HTML,
        r#"<p id=x>start</p><script>
        let n=0;
        for(const url of ['http://example.org/x','https://example.org:444/a','/a#x','data:,x']) {
            try {new Worker(url)}catch(e){if(e.name==='SecurityError')n++}
        }
        document.getElementById('x').textContent=n;
    </script>"#,
    );
    assert_eq!(page_text(&app).trim(), "4");
    assert_eq!(table.urls(), [HERE]);
    let url = "http://example.org/page";
    let mut app = app_over(Arc::new(site().page(url, "text/html", html)));
    app.script = true;
    app.open(url);
    settle(&mut app);
    assert_eq!(page_text(&app).trim(), "undefined");
}

#[test]
fn source_mime_redirect_policy_and_blocking() {
    for table in [
        site().page(SOURCE, "text/plain", "postMessage('wrong')"),
        site().redirect(SOURCE, "/other.js").page(
            "https://example.org/other.js",
            "text/javascript",
            "postMessage('wrong')",
        ),
        site().reply(
            SOURCE,
            200,
            &[
                ("content-type", "text/javascript"),
                ("content-security-policy", "default-src 'none'"),
            ],
            b"postMessage('wrong')",
        ),
    ] {
        let (mut app, table) = open(table.page(HERE, "text/html", PAGE));
        await_text(&mut app, "error");
        assert_eq!(table.urls(), [HERE, SOURCE]);
    }
    let table = Arc::new(site().page(HERE, "text/html", PAGE).page(
        SOURCE,
        "text/javascript",
        "postMessage('wrong')",
    ));
    let mut app = blocking_app(&table, "/assets/worker.js$script\n");
    app.script = true;
    app.open(HERE);
    settle(&mut app);
    await_text(&mut app, "error");
    assert_eq!(table.urls(), [HERE]);
}

#[test]
fn workers_still_run_after_many_classics_and_cancel_outstanding_sources() {
    let prefix = "<script src='/counter'></script>".repeat(32);
    let (mut app, table) = open(
        site()
            .page(HERE, "text/html", &format!("{prefix}{PAGE}"))
            .page("https://example.org/counter", "text/javascript", "1")
            .page(SOURCE, "text/javascript", "postMessage('ready')"),
    );
    await_text(&mut app, "ready");
    assert_eq!(table.urls().len(), 34);
    let (g, release) = gate(
        site()
            .page(HERE, "text/html", PAGE)
            .page(SOURCE, "text/javascript", "postMessage('late')"),
        &[SOURCE],
    );
    let mut app = app_over(g.clone());
    app.script = true;
    app.open(HERE);
    settle(&mut app);
    wait(&mut app, |_| started(&g).contains(&SOURCE.to_string()));
    assert_eq!(app.slots.out(), 1);
    key(&mut app, "Escape");
    release.send(()).unwrap();
    slots_free(&app);
    settle(&mut app);
    assert_ne!(page_text(&app).trim(), "late");
}

#[test]
fn worker_decoding_is_utf8_even_on_a_legacy_document() {
    let (mut app, _) = open(
        site()
            .page(HERE, "text/html; charset=windows-1252", PAGE)
            .page(SOURCE, "text/javascript", "postMessage('é')"),
    );
    await_text(&mut app, "é");
}

#[test]
fn terminating_a_loading_worker_advances_the_queue_before_its_source_returns() {
    let next = "https://example.org/assets/next.js";
    let body = format!(
        r#"{PAGE}<script>
        x.addEventListener("click",()=>w.terminate());
        const second=new Worker('next.js');
        second.onmessage=e=>x.textContent=e.data;
    </script>"#
    );
    let (g, release) = gate(
        site()
            .page(HERE, "text/html", &body)
            .page(SOURCE, "text/javascript", "postMessage('late')")
            .page(next, "text/javascript", "postMessage('second')"),
        &[SOURCE],
    );
    let mut app = app_over(g.clone());
    app.script = true;
    app.open(HERE);
    settle(&mut app);
    wait(&mut app, |_| out(&g) == 2);
    relaid(&mut app);
    dispatch(&mut app);
    await_text(&mut app, "second");
    assert_eq!(started(&g), [HERE, SOURCE, next]);
    release.send(()).unwrap();
    slots_free(&app);
    settle(&mut app);
    assert_eq!(page_text(&app).trim(), "second");
}

#[test]
fn returning_to_a_parked_page_rejects_its_cancelled_handoff() {
    let (g, release) = gate(
        site()
            .page(HERE, "text/html", PAGE)
            .page(SOURCE, "text/javascript", "postMessage('late')"),
        &[SOURCE],
    );
    let mut app = app_over(g.clone());
    app.script = true;
    app.open(HERE);
    settle(&mut app);
    wait(&mut app, |_| out(&g) == 2);
    key(&mut app, "C-t");
    release.send(()).unwrap();
    slots_free(&app);
    key(&mut app, "C-1");
    settle(&mut app);
    await_text(&mut app, "error");
    assert_eq!(started(&g), [HERE, SOURCE]);
}
