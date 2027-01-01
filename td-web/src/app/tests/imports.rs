//! Dynamic module loading through the displayed document's worker handoff.
use super::*;

const DOC: &str = "https://example.org/index.html";
const LIB: &str = "https://example.org/lib.js";
const MAIN: &str = "https://example.org/main.js";
const JS: &str = "text/javascript";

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

#[cfg(test)]
mod import_map {
    use super::*;

    #[test]
    fn scopes_follow_redirects_while_entries_and_map_values_use_their_own_bases() {
        const FINAL: &str = "https://example.org/v2/main.js";
        const A: &str = "https://example.org/assets/a.js";
        const B: &str = "https://example.org/assets/lib/b.js";
        const C: &str = "https://example.org/assets/c.js";
        for attr in ["", "async"] {
            let html = format!(
                r#"<base href="/assets/"><p>loading</p>
                <script type="IMPORTMAP">{{
                  "imports":{{"/main.js":"/wrong.js","pkg/":"./vendor/","./old":"./c.js"}},
                  "scopes":{{"/v2/":{{"pkg/":"./lib/"}},"/v2/main.js":{{"pkg/a":"./a.js"}}}}
                }}</script>
                <script type=module src="/main.js" {attr}></script>"#
            );
            let table = Arc::new(
                Table::default()
                    .page(DOC, "text/html", &html)
                    .redirect(MAIN, FINAL)
                    .page(
                        FINAL,
                        JS,
                        "import {a} from 'pkg/a'; import {b} from 'pkg/b.js';
                    document.querySelector('p').textContent=a+b",
                    )
                    .page(A, JS, "export {c as a} from '/assets/./old'")
                    .page(B, JS, "export const b='B'")
                    .page(C, JS, "export const c='A'"),
            );
            let mut app = app_over(table.clone());
            if !attr.is_empty() {
                app.storage.isolate(app.renderer.budget());
            }
            app.script = true;
            app.open(DOC);
            settle(&mut app);
            wait(&mut app, finished);
            assert_eq!(table.urls(), [DOC, MAIN, FINAL, A, B, C]);
            assert_eq!(page_text(&app).trim(), "AB");
        }
    }

    #[test]
    fn a_classic_keeps_the_original_map_across_document_changes() {
        const MAPPED: &str = "https://example.org/assets/lib.js";
        let table = Arc::new(
            Table::default()
                .page(
                    DOC,
                    "text/html",
                    r#"
            <base href="/assets/"><p>loading</p>
            <script type=importmap>{"imports":{"alias":"./lib.js"}}</script>
            <script>
              document.querySelector("base").remove();
              document.querySelector("script").remove();
              import("alias").then(m=>document.querySelector("p").textContent=m.msg)
            </script>"#,
                )
                .page(MAPPED, JS, "export const msg='ok'"),
        );
        let mut app = start(table.clone());
        wait(&mut app, finished);
        assert_eq!(table.urls(), [DOC, MAPPED]);
        assert_eq!(page_text(&app).trim(), "ok");
    }

    #[test]
    fn blocked_absent_and_late_mappings_reject_before_loading_a_single_dependency() {
        const MAP: &str = r#"<script type=importmap>{"imports":{"pkg":"/lib.js"}}</script>"#;
        const ENTRY: &str = "<script type=module src='/main.js'></script>";
        for before in [
            "",
            "<script type=importmap>{</script>",
            r#"<script type=importmap>{"imports":{"pkg":null}}</script>"#,
            r#"<script type=importmap src="/map.json">{"imports":{"pkg":"/lib.js"}}</script>"#,
            r#"<template><script type=importmap>{"imports":{"pkg":"/lib.js"}}</script></template>"#,
        ] {
            let html = format!("<p>loading</p>{before}{ENTRY}{MAP}");
            let table = Arc::new(Table::default().page(DOC, "text/html", &html).page(
                MAIN,
                JS,
                "import './one.js';import 'pkg'",
            ));
            let mut app = start(table.clone());
            wait(&mut app, finished);
            assert_eq!(table.urls(), [DOC, MAIN], "{before}");
        }
    }
}

#[test]
fn inline_classic_imports_a_graph_after_the_first_click() {
    const FIRST: &str = "https://example.org/assets/start.js";
    const FINAL: &str = "https://example.org/v2/app.js?next";
    const LEAF: &str = "https://example.org/v2/model.js";
    let table = Arc::new(Table::default()
        .page(DOC, "text/html", r#"<base href="/assets/"><p id=x>start</p>
         <script>
           const x = document.getElementById("x");
           x.addEventListener("click", async () => {
              const a = await import("./start.js");
              x.textContent = a.next();
           });
         </script>"#)
        .redirect(FIRST, FINAL)
        .page(FINAL, JS, "import { add } from './model.js';export function next(){return import.meta.url+':'+add()}")
        .page(LEAF, JS, "let count=0;export function add(){return ++count}"));
    let mut app = start(table.clone());
    relaid(&mut app);
    assert_eq!(table.urls(), [DOC]);
    for i in 1..=2 {
        app.click_at(point(&app, 0, 1), i * 5000);
        wait(&mut app, finished);
        assert_eq!(page_text(&app).trim(), format!("{FINAL}:{i}"));
        assert_eq!(table.urls(), [DOC, FIRST, FINAL, LEAF]);
        assert_eq!(app.slots.out(), 0);
    }
    let requests = asks(&table, "");
    let deadline = requests[1].1.deadline.unwrap();
    assert!(requests
        .iter()
        .skip(1)
        .all(|(_, ask)| ask.public && ask.deadline.is_some() && ask.limit == 4 << 20));
    assert_eq!(requests[2].1.deadline, Some(deadline));
    assert!(requests[3].1.deadline.unwrap() > deadline);
}

#[test]
fn external_classic_resolves_imports_at_its_final_response_url() {
    const REDIRECT: &str = "https://example.org/v2/main.js";
    const SOURCE: &str = "https://example.org/v2/lib.js";
    let table = Arc::new(
        Table::default()
            .page(
                DOC,
                "text/html",
                r#"<base href="/other/"><p id=x>.</p>
        <script src="/main.js"></script>"#,
            )
            .redirect(MAIN, REDIRECT)
            .page(
                REDIRECT,
                JS,
                "import('./lib.js').then(m=>document.getElementById('x').textContent=m.answer)",
            )
            .page(SOURCE, JS, "export const answer='ok'"),
    );
    let mut app = start(table.clone());
    wait(&mut app, finished);
    assert_eq!(table.urls(), [DOC, MAIN, REDIRECT, SOURCE]);
    assert_eq!(page_text(&app).trim(), "ok");
}

#[test]
fn dynamic_import_and_fetch_share_the_task_lane_and_the_static_map_is_preserved() {
    const API: &str = "https://example.org/status";
    let table = Arc::new(
        Table::default()
            .page(
                DOC,
                "text/html",
                r#"<p id=x>.</p>
        <script type=module src="/main.js"></script>"#,
            )
            .page(
                MAIN,
                JS,
                r#"
            import { n, add } from './lib.js';
            const request=fetch('/status');
            const a=await import('./lib.js');
            const b=await import('./lib.js');
            add();
            const s=await (await request).text();
            document.getElementById('x').textContent=[a===b,n,a.n,b.n,s].join(':');
        "#,
            )
            .page(LIB, JS, "export let n=0;export function add(){n++}")
            .page(API, "text/plain", "ok"),
    );
    let mut app = start(table.clone());
    wait(&mut app, finished);
    assert_eq!(page_text(&app).trim(), "true:1:1:1:ok");
    assert_eq!(table.urls(), [DOC, MAIN, LIB, API]);
}

#[test]
fn a_parked_import_stops_before_another_hop_and_returns_a_usable_map() {
    const AGAIN: &str = "https://example.org/again.js";
    let table = Table::default()
        .page(
            DOC,
            "text/html",
            r#"<p id=x>.</p>
          <script type=module>
            import { n } from './lib.js';
            const x=document.getElementById('x');
            try { await import('./main.js');x.textContent='late'; }
            catch {
              const m = await import('./again.js');
              x.textContent = n + m.answer;
            }
          </script>"#,
        )
        .page(LIB, JS, "export const n='old:'")
        .reply(
            MAIN,
            302,
            &[("location", "/late"), ("set-cookie", "late=1; Secure")],
            b"",
        )
        .page(AGAIN, JS, "export const answer='new'");
    let (gate, release) = gate(table, &[MAIN]);
    let mut app = start(gate.clone());
    wait(&mut app, |_| out(&gate) == 3);
    assert_eq!(app.slots.out(), 1);
    key(&mut app, "C-t");
    key(&mut app, "C-1");
    app.poll(0);
    assert!(app.current.task.is_none());
    assert!(app.current.doc.script.as_ref().unwrap().request.is_some());
    release.send(()).unwrap();
    slots_free(&app);
    wait(&mut app, finished);
    assert_eq!(page_text(&app).trim(), "old:new");
    assert_eq!(started(&gate), [DOC, LIB, MAIN, AGAIN]);
    assert_eq!(gate.table.sent().last().unwrap().1, "");
}

#[test]
fn dynamic_imports_obey_script_blocking_and_refuse_bad_sources() {
    let table = Arc::new(
        Table::default()
            .page(
                DOC,
                "text/html",
                r#"<p id=x>.</p>
            <script>
            const failed = p => p.then(()=>0,()=>1);
            Promise.all([
                failed(import('./blocked')),
                failed(import('https://example.org:444/port.js')),
                failed(import('http://example.org/down')),
                failed(import('./main.js')),
                failed(import('./lib.js')),
                failed(import('bare'))
            ]).then(r=>document.getElementById('x').textContent=r.join(''));
            </script>"#,
            )
            .redirect(MAIN, "https://other.example.org/cross")
            .page(LIB, "text/plain", "export default 1"),
    );
    let mut app = blocking_app(&table, "||example.org/blocked$script\n");
    app.script = true;
    app.open(DOC);
    settle(&mut app);
    wait(&mut app, finished);
    assert_eq!(page_text(&app).trim(), "111111");
    assert_eq!(table.urls(), [DOC, MAIN, LIB]);
    assert_eq!(app.current.tally.as_ref().unwrap().count(), 1);
}

#[test]
fn successive_imports_after_many_classics() {
    let classics = "<script src=/c></script>".repeat(31);
    let markup = format!(
        r#"<p id=x>.</p>{classics}<script type=module>
            const a=await import('./main.js');
            const b=await import('./lib.js'); document.getElementById('x').textContent=a.value+b.default
            </script>"#
    );
    let table = Arc::new(
        Table::default()
            .page(DOC, "text/html", &markup)
            .page("https://example.org/c", JS, "0")
            .page(MAIN, JS, "export const value='loaded'")
            .page(LIB, JS, "export default 1"),
    );
    let mut app = start(table.clone());
    wait(&mut app, finished);
    assert_eq!(table.urls().len(), 34);
    assert_eq!(table.urls().last().unwrap(), LIB);
    assert_eq!(page_text(&app).trim(), "loaded1");
}

#[test]
fn failed_worker_spawn_returns_the_map_for_the_next_import() {
    let table = Arc::new(
        Table::default()
            .page(
                DOC,
                "text/html",
                r#"<p id=x>ready</p><script>
              const x=document.getElementById('x');
              x.addEventListener("click", async ()=>{
                try { x.textContent = (await import('./main.js')).report() }
                catch { x.textContent = 'failed' }
              });
            </script>"#,
            )
            .page(MAIN, JS, "export function report(){return 'done'}"),
    );
    let mut app = start(table.clone());
    relaid(&mut app);
    let tally = app.current.tally.take();
    app.click_at(point(&app, 0, 1), 5000);
    wait(&mut app, finished);
    assert_eq!(table.urls(), [DOC]);
    assert_eq!(page_text(&app).trim(), "failed");
    app.current.tally = tally;
    app.click_at(point(&app, 0, 1), 10000);
    wait(&mut app, finished);
    assert_eq!(table.urls(), [DOC, MAIN]);
    assert_eq!(page_text(&app).trim(), "done");
    assert_eq!(app.slots.out(), 0);
}

#[test]
fn pending_fetches_and_imports_alternate() {
    const ONE: &str = "https://example.org/one";
    const TWO: &str = "https://example.org/two";
    let html = r#"<p id=x>.</p>
        <script>Promise.all([
            fetch('/one'),fetch('/two'),import('./main.js'),import('./lib.js')
        ]).then(()=>document.getElementById('x').textContent='ok')</script>"#;
    let table = Arc::new(
        Table::default()
            .page(DOC, "text/html", html)
            .page(ONE, "text/plain", "one")
            .page(TWO, "text/plain", "two")
            .page(MAIN, JS, "0")
            .page(LIB, JS, "0"),
    );
    let mut app = start(table.clone());
    wait(&mut app, finished);
    assert_eq!(page_text(&app).trim(), "ok");
    assert_eq!(table.urls(), [DOC, ONE, MAIN, TWO, LIB]);
}

#[test]
fn cancelled_dependency_discards_the_partial_graph_and_allows_retry() {
    let classics = "<script src='/c'></script>".repeat(28);
    let html = format!(
        r#"<p id=x>.</p>{classics}<script>
       const x=document.getElementById('x');
       import('./main.js').catch(async()=>{{
         const m=await import('./main.js');
         x.textContent=m.result;
         try {{await import('./over.js')}} catch {{ x.textContent+='!' }}
       }});
       </script>"#
    );
    let table = Table::default()
        .page(DOC, "text/html", &html)
        .page("https://example.org/c", JS, "0")
        .page(
            MAIN,
            JS,
            "import { value } from './lib.js';export const result=value",
        )
        .page(LIB, JS, "export const value='retried'");
    let (gate, release) = gate(table, &[LIB]);
    let mut app = start(gate.clone());
    wait(&mut app, |_| out(&gate) == 31);
    key(&mut app, "C-t");
    key(&mut app, "C-1");
    release.send(()).unwrap();
    release.send(()).unwrap();
    wait(&mut app, finished);
    assert_eq!(page_text(&app).trim(), "retried!");
    assert_eq!(
        &started(&gate)[29..],
        [MAIN, LIB, MAIN, LIB, "https://example.org/over.js"]
    );
}
