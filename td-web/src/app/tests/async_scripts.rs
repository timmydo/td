//! Async script entries arrive as tasks on the displayed HTTPS document.
use super::*;

const DOC: &str = "https://example.org/index.html";
const START: &str = "https://example.org/start.js";
const APP: &str = "https://example.org/v2/app.js";
const MODEL: &str = "https://example.org/v2/model.js";
const JS: &str = "text/javascript";
const HTML: &str = "text/html";

fn start(fetcher: Arc<dyn Fetcher>) -> App {
    let mut app = app_over(fetcher);
    app.script = true;
    app.open(DOC);
    settle(&mut app);
    app
}

fn finished(app: &App) -> bool {
    app.current.task.is_none()
        && app
            .current
            .doc
            .script
            .as_ref()
            .is_none_or(|s| s.request.is_none())
}

#[test]
fn the_displayed_document_can_run_timers_while_an_async_classic_loads() {
    let (gate, release) = gate(
        Table::default()
            .page(
                DOC,
                HTML,
                r#"<p id=x>.</p>
             <script async src="/start.js" id=s></script>
             <script>
               const x=document.getElementById('x');
               document.getElementById('s').addEventListener('load',()=>x.textContent+='L');
               document.addEventListener('DOMContentLoaded',()=>x.textContent+='D');
               setTimeout(()=>x.textContent+='T',0);
               x.textContent+='S';
             </script>"#,
            )
            .redirect(START, APP)
            .page(
                APP,
                JS,
                "x.textContent+='A'; import('./model.js').then(m=>x.textContent+=m.answer)",
            )
            .page(MODEL, JS, "export const answer='M'"),
        &[START],
    );
    let mut app = start(gate.clone());
    wait(&mut app, |app| {
        page_text(app).trim() == ".SDT" && out(&gate) == 2
    });
    assert_eq!(app.slots.out(), 1);
    release.send(()).unwrap();
    wait(&mut app, finished);
    assert_eq!(started(&gate), [DOC, START, APP, MODEL]);
    assert_eq!(page_text(&app).trim(), ".SDTALM");
    assert_eq!(app.slots.out(), 0);
}

#[test]
fn async_modules_share_the_static_module_map_and_resolve_after_redirect() {
    let table = Arc::new(
        Table::default()
            .page(
                DOC,
                HTML,
                r#"<p id=x>.</p>
            <script>
              const x=document.getElementById('x');
              document.addEventListener('DOMContentLoaded',()=>x.textContent+='D')
            </script>
            <script type=module async src="/start.js"></script>
            <script type=module async>
               import { n } from '/v2/model.js';
               x.textContent+='I'+n;
            </script>
            <script type=module>import { n } from '/v2/model.js';x.textContent+=n;</script>"#,
            )
            .page(MODEL, JS, "export let n=1;export function add(){n++}")
            .redirect(START, APP)
            .page(
                APP,
                JS,
                "import { add } from './model.js';add();x.textContent+='E'",
            ),
    );
    let mut app = start(table.clone());
    wait(&mut app, finished);
    assert_eq!(page_text(&app).trim(), ".1DEI2");
    assert_eq!(table.urls(), [DOC, MODEL, START, APP]);
}

#[test]
fn async_classics_require_the_document_encoding_or_explicit_utf8() {
    let html = r#"<p id=x>.</p>
        <script async id=s src=/start.js></script>
        <script async src=/v2/app.js></script>
        <script async type=module src=/v2/model.js></script>
        <script>
          const x=document.getElementById('x');
          document.getElementById('s').addEventListener('error',()=>x.textContent+='!');
        </script>"#;
    for (mime, first) in [
        ("text/html; charset=windows-1252", "!"),
        ("text/html; charset=utf-8", "é"),
    ] {
        let table = Arc::new(
            Table::default()
                .page(DOC, mime, html)
                .page(START, JS, "x.textContent+='é'")
                .page(APP, "text/javascript; charset=utf-8", "x.textContent+='ñ'")
                .page(MODEL, JS, "x.textContent+='ü'"),
        );
        let mut app = start(table.clone());
        wait(&mut app, finished);
        assert_eq!(page_text(&app).trim(), format!(".{first}ñü"));
        assert_eq!(table.urls(), [DOC, START, APP, MODEL]);
    }
}

#[test]
fn async_entries_share_the_page_limit_and_do_not_run_without_a_grant() {
    let classics = "<script src='/c'></script>".repeat(31);
    let html = format!(
        r#"<p id=x>.</p>{classics}
        <script async src='/start.js'></script>
        <script async type=module src='/v2/app.js'></script>"#
    );
    let table = Arc::new(
        Table::default()
            .page(DOC, HTML, &html)
            .page("https://example.org/c", JS, "0")
            .page(START, JS, "document.getElementById('x').textContent+='C'")
            .page(APP, JS, "document.getElementById('x').textContent+='M'"),
    );
    let mut app = start(table.clone());
    wait(&mut app, finished);
    assert_eq!(page_text(&app).trim(), ".C");
    assert_eq!(table.urls().len(), 33);
    assert_eq!(table.urls().last().unwrap(), START);
    key(&mut app, "C-S-j");
    settle(&mut app);
    assert!(app.current.doc.script.is_none());
    assert_eq!(table.urls().len(), 34);
}

#[test]
fn async_entries_obey_origin_blocking_and_strict_response_checks() {
    let html = r#"<p id=x>.</p>
        <script async src='https://user@example.org/c'></script>
        <script async src='http://example.org/c'></script>
        <script async src='/unused.js#one'></script>
        <script async type=module src='https://example.org:444/m'></script>
        <script async src='/start.js'></script>
        <script async src='/v2/app.js'></script>
        <script async type=module src='/v2/model.js'></script>
        <script>
          const x=document.getElementById('x');
          document.querySelectorAll('script[async]').forEach(s=>s.addEventListener('error',()=>x.textContent+='E'));
        </script>"#;
    let table = Arc::new(
        Table::default()
            .page(DOC, HTML, html)
            .redirect(START, "/blocked")
            .page(APP, "text/plain", "x.textContent+='bad'")
            .redirect(MODEL, "https://other.example.org/foreign"),
    );
    let mut app = blocking_app(&table, "||example.org/blocked$script\n");
    app.script = true;
    app.open(DOC);
    settle(&mut app);
    wait(&mut app, finished);
    assert_eq!(table.urls(), [DOC, START, APP, MODEL]);
    assert_eq!(page_text(&app).trim(), ".EEEEEEE");
    assert_eq!(app.current.tally.as_ref().unwrap().count(), 1);
}

#[test]
fn async_scripts_need_both_https_and_ordinary_script_admission() {
    let html = r#"<p id=x>.</p>
        <script async type=module>document.getElementById('x').textContent+='!'</script>
        <script async src='/start.js'></script>
        <script async type=module src='/v2/app.js'></script>"#;
    let mime = ("content-type", HTML);
    let csp = ("content-security-policy", "script-src 'none'");
    for (page, enabled, headers) in [
        (DOC, false, &[mime][..]),
        (DOC, true, &[mime, csp]),
        ("http://example.org/", true, &[mime]),
    ] {
        let table = Arc::new(Table::default().reply(page, 200, headers, html.as_bytes()));
        let mut app = app_over(table.clone());
        app.script = enabled;
        app.open(page);
        settle(&mut app);
        wait(&mut app, finished);
        assert_eq!(table.urls(), [page]);
        assert_eq!(page_text(&app).trim(), ".");
    }
}

#[test]
fn escape_interrupts_an_async_redirect_before_it_can_send_another_request() {
    let (gate, release) = gate(
        Table::default()
            .page(
                DOC,
                HTML,
                "<p>wait</p><script async src='/start.js'></script>",
            )
            .reply(
                START,
                302,
                &[("location", APP), ("set-cookie", "late=1; Secure")],
                b"",
            )
            .page(MODEL, "text/plain", "next"),
        &[START],
    );
    let mut app = start(gate.clone());
    wait(&mut app, |_| out(&gate) == 2);
    assert!(app.stop());
    release.send(()).unwrap();
    slots_free(&app);
    app.open(MODEL);
    settle(&mut app);
    assert_eq!(started(&gate), [DOC, START, MODEL]);
    assert_eq!(gate.table.sent().last().unwrap().1, "");
}
