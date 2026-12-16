//! Script Fetch goes through the same service as other page requests.
use super::*;

const DOC: &str = "https://example.org/news/article";
const API: &str = "https://example.org/news/api";
const ALT: &str = "https://example.org/status";
const OTHER: &str = "https://example.org:444/api";

fn start(site: Table) -> (App, Arc<Table>) {
    let table = Arc::new(site);
    let mut app = app_over(table.clone());
    app.script = true;
    app.open(DOC);
    settle(&mut app);
    (app, table)
}

fn wait(app: &mut App, want: &str) {
    let deadline = std::time::Instant::now() + WAIT;
    while std::time::Instant::now() < deadline {
        app.poll(0);
        if page_text(app).trim() == want {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert_eq!(page_text(app).trim(), want);
}

#[test]
fn redirect_json_cookie_and_status() {
    let (mut app, table) = start(
        site()
            .page(
                DOC,
                "text/html",
                r#"<base href="https://other.example/"><p id=x>before</p><script>
            const x=document.getElementById('x');
            fetch("api#fragment").then(async r=>{
              sessionStorage.seen=[r.status,r.ok,r.redirected,r.url,(await r.json()).n].join('/');
              x.textContent=sessionStorage.seen;
            });
            </script>"#,
            )
            .reply(
                API,
                302,
                &[("location", ALT), ("set-cookie", "v=1; Path=/; Secure")],
                b"",
            )
            .reply(ALT, 404, &[], b"\xef\xbb\xbf{\"n\":42}"),
    );
    assert_eq!(page_text(&app).trim(), "before");
    wait(&mut app, "404/false/true/https://example.org/status/42");
    assert_eq!(
        table.sent(),
        [
            (DOC.into(), "".into()),
            (API.into(), "".into()),
            (ALT.into(), "v=1".into())
        ]
    );
    for (_, ask) in table.asked.lock().unwrap().iter().skip(1) {
        assert!(ask.public && ask.deadline.is_some());
        assert_eq!(ask.limit, 4 << 20);
    }
    assert_eq!(app.slots.out(), 0);
}

#[test]
fn only_same_origin_public_https_get() {
    let (mut app, table) = start(
        site()
            .page(
                DOC,
                "text/html",
                r#"<p id=x>before</p><script>
          const x=document.getElementById('x');
          const failed=p=>p.then(()=>0,e=>e instanceof TypeError?1:0);
          Promise.all([failed(fetch('https://example.org:444/api')),
             failed(fetch('http://example.org/api')),
             failed(fetch('api',{method:'POST',body:'no'})).then(a=>
                failed(fetch('api',{method:'POST',body:new Blob(['no'])})).then(b=>a+b)),
             failed(fetch('api'))]).then(a=>x.textContent=a.join(''));
          </script>"#,
            )
            .redirect(API, OTHER)
            .page(OTHER, "text/plain", "no"),
    );
    wait(&mut app, "1121");
    assert_eq!(
        table.sent(),
        [(DOC.into(), "".into()), (API.into(), "".into())]
    );
}

#[test]
fn omit_and_redirect_error() {
    let (mut app, table) = start(
        site()
            .reply(
                DOC,
                200,
                &[
                    ("content-type", "text/html"),
                    ("set-cookie", "v=1; Path=/; Secure"),
                ],
                br#"<p id=x>before</p><script>
         fetch('api',{credentials:'omit',redirect:'error'}).catch(()=>fetch('/status'))
           .then(r=>r.text()).then(t=>document.getElementById('x').textContent=t);
        </script>"#,
            )
            .reply(
                API,
                302,
                &[("location", ALT), ("set-cookie", "q=2; Path=/; Secure")],
                b"",
            )
            .page(ALT, "text/plain", "done"),
    );
    wait(&mut app, "done");
    assert_eq!(
        table.sent(),
        [
            (DOC.into(), "".into()),
            (API.into(), "".into()),
            (ALT.into(), "v=1".into())
        ]
    );
}

#[test]
fn http_has_no_queue() {
    const HTTP: &str = "http://example.org/";
    let mut app = app_over(Arc::new(site().page(
        HTTP,
        "text/html",
        r#"<p id=x>before</p><script>
        document.getElementById('x').textContent=typeof fetch;
    </script>"#,
    )));
    app.script = true;
    app.open(HTTP);
    settle(&mut app);
    assert_eq!(page_text(&app).trim(), "undefined");
}

#[test]
fn blocked_redirect_binary_reply_and_ambiguous_location() {
    let table = Arc::new(
        site()
            .page(
                DOC,
                "text/html",
                r#"<p id=x>before</p><script>
        const failed=p=>p.then(()=>0,e=>e instanceof TypeError?1:0);
        const bytes=fetch('/text').then(async r=>{
            const raw=await r.clone().bytes(), blob=await r.clone().blob();
            if(raw.join()!=='239,187,191,255' || blob.size!==4 || await r.text()!=='\ufffd') return 0;
            return 2;
        });
        Promise.all([failed(fetch('api')),bytes,failed(fetch('/ambiguous'))])
            .then(a=>document.getElementById('x').textContent=a.join(''));
        </script>"#,
            )
            .redirect(API, ALT)
            .reply("https://example.org/text", 200, &[], b"\xef\xbb\xbf\xff")
            .reply(
                "https://example.org/ambiguous",
                302,
                &[("location", ALT), ("location", OTHER)],
                b"",
            )
            .page(ALT, "text/plain", "no"),
    );
    let mut app = blocking_app(&table, "/status$xmlhttprequest\n");
    app.script = true;
    app.open(DOC);
    settle(&mut app);
    wait(&mut app, "121");
    assert_eq!(app.current.tally.as_ref().unwrap().count(), 1);
    assert_eq!(table.sent().len(), 4);
}

#[test]
fn escape_navigation_parking_and_abort_while_a_get_is_out() {
    struct Slow {
        table: Table,
        asked: mpsc::Sender<()>,
        release: Mutex<mpsc::Receiver<()>>,
    }

    impl Fetcher for Slow {
        fn get(&self, url: &str, ask: Ask, cookie: &str) -> Result<fetch::Reply, String> {
            if url == API {
                self.asked.send(()).unwrap();
                self.release.lock().unwrap().recv_timeout(WAIT).unwrap();
            }
            self.table.get(url, ask, cookie)
        }
    }

    for stop in [
        "escape", "navigate", "park", "abort", "toggle", "private", "own",
    ] {
        let (asked, seen) = mpsc::channel();
        let (go, release) = mpsc::channel();
        let fixture = Arc::new(Slow {
            table: site()
                .page(
                    DOC,
                    "text/html",
                    r#"<p id=x>before</p><script>
                const c=new AbortController();
                const x=document.getElementById('x');
                fetch('api',{signal:c.signal}).then(()=>x.textContent='late',
                   e=>x.textContent=e.name);
                x.addEventListener('click',()=>c.abort());
                </script>"#,
                )
                .reply(
                    API,
                    302,
                    &[("set-cookie", "late=1; Path=/; Secure"), ("location", ALT)],
                    b"",
                )
                .page(ALT, "text/plain", "late")
                .page("https://example.org/next", "text/plain", "next"),
            asked,
            release: Mutex::new(release),
        });
        let mut app = app_over(fixture.clone());
        app.script = true;
        app.open(DOC);
        settle(&mut app);
        seen.recv_timeout(WAIT).unwrap();
        assert_eq!(app.slots.out(), 1);
        let held = (matches!(stop, "private" | "own")).then(|| hold_render(&app));
        match stop {
            "private" => key(&mut app, "C-S-p"),
            "own" => app.show_own(Document::blank()),
            "navigate" => {
                app.open("https://example.org/next");
                settle(&mut app);
                assert_eq!(page_text(&app).trim(), "next");
            }
            "park" => key(&mut app, "C-t"),
            "toggle" => {
                key(&mut app, "C-S-j");
                settle(&mut app);
                assert!(app.current.doc.script.is_none());
            }
            "abort" => {
                let at = point(&app, 0, 1);
                app.click_at(at, 5000);
                wait(&mut app, "AbortError");
            }
            _ => assert!(app.stop()),
        }
        assert_eq!(app.slots.out(), 1);
        go.send(()).unwrap();
        let deadline = Instant::now() + WAIT;
        while app.slots.out() > 0 {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(2));
        }
        drop(held);
        if stop == "private" {
            key(&mut app, "C-S-p");
        }
        if stop == "park" {
            key(&mut app, "C-1");
            wait(&mut app, "TypeError");
        }
        assert!(
            fixture.table.sent().iter().all(|(url, _)| url != ALT),
            "{stop}"
        );
        app.open("https://example.org/next");
        settle(&mut app);
        assert_eq!(fixture.table.sent().last().unwrap().1, "", "{stop}");
    }
}

#[test]
fn no_request_for_userinfo_other_schemes_or_head() {
    let (mut app, table) = start(site().page(
        DOC,
        "text/html",
        r#"<p id=x>before</p><script>
        const failed=p=>p.then(()=>0,e=>e instanceof TypeError?1:0);
        Promise.all([failed(fetch("https://user@example.org/news/api")),
            failed(fetch("data:text/plain,ok")),failed(fetch("javascript:0")),
            failed(fetch("api",{method:"HEAD"}))])
          .then(a=>document.getElementById("x").textContent=a.join(""));
    </script>"#,
    ));
    wait(&mut app, "1111");
    assert_eq!(table.sent().len(), 1);
}

#[test]
fn redirect_error_checks_status_before_location_and_follow_stops_at_five() {
    let mut table = site()
        .page(
            DOC,
            "text/html",
            r#"<p id=x>before</p><script>
        const read=p=>p.then(r=>r.status+":"+r.redirected,e=>e.name);
        Promise.all([read(fetch("api",{redirect:"error"})),read(fetch("api")),
          read(fetch("/1")), read(fetch("/0"))])
          .then(a=>document.getElementById("x").textContent=a.join(" "));
    </script>"#,
        )
        .reply(API, 302, &[], b"")
        .page("https://example.org/6", "text/plain", "ok");
    for i in 0..6 {
        table = table.redirect(&format!("https://example.org/{i}"), &format!("/{}", i + 1));
    }
    let (mut app, table) = start(table);
    wait(&mut app, "TypeError 302:false 200:true TypeError");
    assert_eq!(table.sent().len(), 1 + 2 + 6 + 6);
}

#[test]
fn blocking_repaints_the_tally_without_a_dom_change() {
    let table = Arc::new(site().page(
        DOC,
        "text/html",
        "<p>unchanged</p><script>fetch('/status').catch(()=>{})</script>",
    ));
    let mut app = blocking_app(&table, "/status$xmlhttprequest\n");
    app.script = true;
    app.open(DOC);
    settle(&mut app);
    app.redraw = false;
    let deadline = Instant::now() + WAIT;
    while app.current.task.is_some() || app.current.doc.script.as_ref().unwrap().request.is_some() {
        assert!(Instant::now() < deadline);
        app.poll(0);
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(app.current.tally.as_ref().unwrap().count(), 1);
    assert!(app.redraw);
}

#[test]
fn refused_worker_yields_to_a_due_timer() {
    let (mut app, table) = start(site().page(
        DOC,
        "text/html",
        r#"<p id=x>.</p><script>
        const x=document.getElementById("x");
        setTimeout(()=>{
            fetch("api").catch(()=>x.textContent+="B");
            setTimeout(()=>x.textContent+="A",0);
        },0);
    </script>"#,
    ));
    // A document without a tally cannot hand its request to a worker.
    app.current.tally = None;
    for _ in 0..6 {
        drained(&app.renderer);
        app.poll(0);
    }
    assert_eq!(page_text(&app).trim(), ".AB");
    assert_eq!(table.sent().len(), 1);
    assert_eq!(app.slots.out(), 0);
}

#[test]
fn awaiting_a_fetch_in_an_inline_module_uses_the_page_policy() {
    let (mut app, table) = start(
        Table::default()
            .page(
                DOC,
                "text/html",
                r#"<p id=x>before</p><script type=module>
            const x=document.getElementById('x');
            try {await fetch('https://example.org:444/api')}
            catch(e){x.textContent=e.name}
            const response=await fetch('api');
            export const seen=await response.text();
            sessionStorage.result=seen;
            x.textContent+=':'+sessionStorage.result;
            </script>"#,
            )
            .page(API, "text/plain", "answer"),
    );
    wait(&mut app, "TypeError:answer");
    assert_eq!(table.urls(), [DOC, API]);
}
