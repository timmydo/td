//! The browser admits only self-contained inline module sources.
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
fn no_module_dependency_requests_or_dynamic_compilation() {
    let markup = r#"<p id=x>.</p>
        <script type=module src=/external.js>document.getElementById('x').textContent+='fallback'</script>
        <script type=module async>document.getElementById('x').textContent+='async'</script>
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
    assert_eq!(table.urls(), [PAGE]);
    assert_eq!(page_text(&app).trim(), ".ie!");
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
        let html = format!("{MODULE}{suffix}");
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
    let markup = r#"<p id=x>.</p><script type=module>
        document.getElementById('x').textContent=typeof fetch;
    </script>"#;
    let table = Arc::new(Table::default().page(url, "text/html", markup));
    let mut app = app_over(table.clone());
    app.script = true;
    app.open(url);
    settle(&mut app);
    assert_eq!(page_text(&app).trim(), "undefined");
    assert_eq!(table.urls(), [url]);
}
