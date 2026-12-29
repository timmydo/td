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

fn refused_script_address(action: &str, length: usize) {
    let html = format!(
        "<script>const prefix='https://example.org/private-token?';try{{{action}}}catch(e){{}}</script>"
    );
    let (app, table) = start(Table::default().page(DOC, "text/html; charset=utf-8", &html));
    assert_eq!(table.urls(), [DOC]);
    let status = app.status_text();
    assert!(
        status.contains("address") && status.contains(&length.to_string()),
        "{status}"
    );
    assert!(
        status.contains(&crate::address::MAX_URL.to_string()),
        "{status}"
    );
    assert!(!status.contains("private-token"));
}

#[test]
fn refused_address_length_script_navigation_names_only_the_size() {
    let bytes = crate::address::MAX_URL + 1;
    refused_script_address(
        &format!("location.assign(prefix+'x'.repeat({bytes}-prefix.length))"),
        bytes,
    );
}

#[test]
fn refused_address_length_includes_the_origin_after_joining() {
    let bytes = crate::address::MAX_URL + 1;
    let path = bytes - "https://example.org/".len();
    refused_script_address(&format!("location.replace('/'+'x'.repeat({path}))"), bytes);
}

#[test]
fn refused_address_length_of_an_oversized_fetch_is_visible() {
    let bytes = crate::address::MAX_URL + 3;
    refused_script_address(
        &format!("fetch(prefix+'x'.repeat({bytes}-prefix.length)).catch(()=>{{}})"),
        bytes,
    );
}

#[test]
fn refused_address_length_counts_the_bytes_of_a_unicode_reference() {
    let count = crate::address::MAX_URL / 2 + 1;
    refused_script_address(&format!("location.assign('é'.repeat({count}))"), count * 2);
}

#[test]
fn refused_address_length_resolved_fetch_counts_the_origin() {
    let bytes = crate::address::MAX_URL + 1;
    let path = bytes - "https://example.org/".len();
    let html = format!(
        r#"<p id=x>started</p><script>
        fetch('/'+'x'.repeat({path})).catch(()=>document.getElementById("x").textContent="done")
        </script>"#
    );
    let (mut app, table) = start(Table::default().page(DOC, "text/html", &html));
    wait(&mut app, "done");
    assert_eq!(table.urls(), [DOC]);
    let status = app.status_text();
    assert!(
        status.contains("address") && status.contains(&bytes.to_string()),
        "{status}"
    );
}

#[test]
fn refused_address_length_repaints_without_a_dom_change() {
    let (mut app, _) = start(Table::default().page(DOC, "text/html", "<p>unchanged</p>"));
    app.poll(0);
    let tally = app.current.tally.as_ref().unwrap().try_clone().unwrap();
    for bytes in [crate::address::MAX_URL + 1, crate::address::MAX_URL + 2] {
        app.redraw = false;
        tally
            .scripts()
            .long_address(td_js_web::address::Length::Bytes(bytes));
        app.poll(0);
        assert!(app.redraw);
        assert!(app.status_text().contains(&bytes.to_string()));
        assert_eq!(tally.scripts().told(), 0);
    }
}

#[test]
fn refused_address_length_across_script_requests() {
    let max = crate::address::MAX_URL;
    let long = |prefix: &str, bytes: usize| format!("{prefix}{}", "a".repeat(bytes - prefix.len()));
    let upgraded = long("http://example.org/private-token?", max);
    let direct = long("https://example.org/private-token?", max + 1);
    let relative = long("/private-token?", max + 1 - "https://example.org".len());
    for (case, target, location) in [
        ("direct", direct.as_str(), None),
        ("upgrade", upgraded.as_str(), None),
        ("join", "api", Some(relative.as_str())),
        ("redirect upgrade", "api", Some(upgraded.as_str())),
        ("service", "api", None),
    ] {
        for method in ["GET", "POST"] {
            for own in [false, true] {
                let headers = if own { r#"{"x-test":"yes"}"# } else { "{}" };
                let set = if own {
                    r#"xhr.setRequestHeader("x-test","yes");"#
                } else {
                    ""
                };
                for (kind, action) in [
                    (
                        "fetch",
                        format!(
                            r#"fetch(target,{{method:"{method}",headers:{headers}}}).catch(done)"#
                        ),
                    ),
                    (
                        "xhr",
                        format!(
                            r#"const xhr=new XMLHttpRequest();xhr.open("{method}",target);{set}xhr.onerror=done;xhr.send()"#
                        ),
                    ),
                ] {
                    let html = format!(
                        r#"<p id=x>pending</p><script>
                        const target="{target}",done=()=>document.getElementById("x").textContent="done";
                        try{{{action}}}catch(e){{done()}}
                    </script>"#
                    );
                    let fields = [
                        ("content-type", "text/html"),
                        ("content-security-policy", "upgrade-insecure-requests"),
                    ];
                    let mut site = Table::default().reply(DOC, 200, &fields, html.as_bytes());
                    if let Some(location) = location {
                        site = site.redirect(API, location);
                    } else if case == "service" {
                        site.refused_redirect = Some(API);
                    }
                    let (mut app, table) = start(site);
                    wait(&mut app, "done");
                    let status = app.status_text();
                    assert!(
                        status.contains("65537") && status.contains("limit 65536 bytes"),
                        "{case} {kind} {method} headers={own}: {status}"
                    );
                    assert!(!status.contains("private-token"));
                    assert_eq!(table.urls().len(), 1 + usize::from(target == "api"));
                }
            }
        }
    }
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
fn long_browser_address_from_script_fetch_preserves_the_origin() {
    let prefix = "https://example.org/";
    let doc = format!("{prefix}{}", "a".repeat(6000 - prefix.len()));
    let api = format!("{prefix}{}", "b".repeat(65536 - prefix.len()));
    let table = Arc::new(site()
        .page(&doc, "text/html", r#"<p>pending</p><script>
        fetch('/'+'b'.repeat(65536-'https://example.org/'.length))
            .then(async r=>document.querySelector('p').textContent=r.url.length+'/'+(await r.text()))
            .catch(()=>document.querySelector('p').textContent='refused');
        </script>"#)
        .reply(&api,200,&[],b"done"));
    let mut app = app_over(table.clone());
    app.script = true;
    app.open(&doc);
    settle(&mut app);
    wait(&mut app, "65536/done");
    assert_eq!(table.urls(), [doc.as_str(), api.as_str()]);
}

#[test]
fn form_data_cross_origin_snapshot_has_only_public_form_data() {
    let (mut app, table) = start(
        site()
            .page(
                DOC,
                "text/html",
                r#"<p>pending</p><form>
          <input name=word value=hello><input type=password name=pass value=secret>
          <input type=file name=pick>
         </form>
         <script>
            const show=v=>document.querySelector('p').textContent=v;
            try {
                const t=new DataTransfer();
                t.items.add(new File(['not chosen'],'faked.txt'));
                document.querySelector('input[type=file]').files=t.files;
                const data=new FormData(document.querySelector('form'));
                fetch("https://example.org:444/api",{method:"POST",body:data})
                    .then(r=>r.text()).then(show,()=>show("denied"));
            } catch(e){show(e.name);}
        </script>"#,
            )
            .reply(OTHER, 200, &[("access-control-allow-origin", "*")], b"ok"),
    );
    wait(&mut app, "ok");
    assert!(table.preflights.lock().unwrap().is_empty());
    let types = table.posted_types.lock().unwrap();
    let boundary = types[0]
        .strip_prefix("multipart/form-data; boundary=")
        .unwrap();
    let sent = table.posts.lock().unwrap();
    let data = core::str::from_utf8(&sent[0].1).unwrap();
    assert!(data.starts_with(&format!("--{boundary}\r\n")));
    assert!(data.ends_with(&format!("--{boundary}--\r\n")));
    assert!(data.contains("name=\"word\"\r\n\r\nhello\r\n"));
    for hidden in ["name=\"pass\"", "secret", "not chosen", "faked.txt"] {
        assert!(!data.contains(hidden));
    }
}

#[test]
fn header_live_get_overrides_accept_and_exposes_no_cookies() {
    let (mut app,table)=start(site()
        .page(DOC,"text/html",r#"<p>pending</p><script>
        const r=new Request("api",{credentials:"omit",headers:{Accept:"application/json","X-Token":"test"}});
        fetch(r).then(async v=>{
          const h=v.clone().headers;
          document.querySelector('p').textContent=h.get('x-token')+'/'+h.get('set-cookie2')+'/'+await v.text();
        });
        r.headers.set("x-token","late");
        </script>"#)
        .reply(API,200,&[("x-token","one"),("X-Token","two"),("Set-Cookie2","no")],b"ok"));
    wait(&mut app, "one, two/null/ok");
    assert_eq!(
        *table.sent_fields.lock().unwrap(),
        [
            (API.into(), "accept".into(), "application/json".into()),
            (API.into(), "x-token".into(), "test".into())
        ]
    );
}

#[test]
fn header_post_to_get_strips_body_fields_and_asks_for_the_rest() {
    let (mut app,table)=start(site()
        .page(DOC,"text/html",r#"<p>pending</p><script>
        fetch("api",{method:"POST",body:"data",headers:{
           Authorization:"secret","Content-Type":"application/json","Content-Language":"en",
           "Content-Encoding":"identity","Content-Location":"/a","X-Token":"ok"}})
          .then(r=>document.querySelector('p').textContent=r.headers.get("x-value")+"/"+r.headers.get("set-cookie"));
        </script>"#)
        .reply(API,303,&[("location",OTHER)],b"")
        .reply(&format!("OPTIONS {OTHER}"),204,&[
            ("access-control-allow-origin","*"),("access-control-allow-headers","*")
        ],b"")
        .reply(OTHER,200,&[("access-control-allow-origin","*"),
            ("access-control-expose-headers","*"),("x-value","yes"),("set-cookie","bad")],b"ok"));
    wait(&mut app, "yes/null");
    assert_eq!(*table.requested.lock().unwrap(), ["x-token"]);
    let sent = table.sent_fields.lock().unwrap();
    assert!(sent.contains(&(API.into(), "content-type".into(), "application/json".into())));
    assert_eq!(sent.iter().filter(|(url, _, _)| url == OTHER).count(), 1);
    assert_eq!(
        sent.last().unwrap(),
        &(OTHER.into(), "x-token".into(), "ok".into())
    );
}

#[test]
fn header_grants_filter_cross_origin_replies_and_remove_cookies() {
    for (grant, result) in [
        ("X-First, x-last", "kept/value/null/null/TypeError"),
        ("x-first", "denied"),
    ] {
        let (mut app, table) = start(site()
            .page(DOC,"text/html",r#"<p>pending</p><script>
            const show=t=>document.querySelector('p').textContent=t;
            fetch("https://example.org:444/api",{headers:{"X-last":"b","X-First":"a",Cookie:"secret"}}).then(r=>{
               const h=r.headers;
               let error='';try{h.set('x','v')}catch(e){error=e.name}
               show(h.get('X-Visible')+'/'+h.get('content-language')+'/'+h.get('x-hidden')+'/'+h.get('Set-Cookie')+'/'+error);
            }).catch(()=>show('denied'));
            </script>"#)
            .reply(&format!("OPTIONS {OTHER}"),204,&[
                ("access-control-allow-origin","*"),("access-control-allow-headers",grant)
            ],b"")
            .reply(OTHER,200,&[("access-control-allow-origin","*"),("x-visible","kept"),
                ("access-control-expose-headers","X-Visible, Set-Cookie"),("content-language","value"),
                ("x-hidden","hidden"),("set-cookie","a=b")],b""));
        wait(&mut app, result);
        assert_eq!(table.preflights.lock().unwrap().len(), 1);
        assert_eq!(*table.requested.lock().unwrap(), ["x-first,x-last"]);
        assert_eq!(table.sent().len(), if result == "denied" { 2 } else { 3 });
    }
}

#[test]
fn header_redirect_strips_authorization_and_preserves_cors_taint_on_return() {
    let (mut app,table)=start(site()
        .page(DOC,"text/html",r#"<p>pending</p><script>
        const x=new XMLHttpRequest();
        x.open('GET','api'); x.setRequestHeader('Authorization','bearer private');
        x.onload=()=>document.querySelector('p').textContent=x.getResponseHeader('x-secret')+'/'+x.getAllResponseHeaders().trim();
        x.onerror=()=>document.querySelector('p').textContent='denied';
        x.send();
        </script>"#)
        .redirect(API,OTHER)
        .reply(OTHER,302,&[("access-control-allow-origin","*"),("location",ALT)],b"")
        .reply(ALT,200,&[("access-control-allow-origin","null"),("content-type","text/plain"),
            ("x-secret","no"),("set-cookie","k=v")],b"ok"));
    wait(&mut app, "null/content-type: text/plain");
    assert_eq!(table.urls(), [DOC, API, OTHER, ALT]);
    assert_eq!(
        *table.sent_fields.lock().unwrap(),
        [(API.into(), "authorization".into(), "bearer private".into())]
    );
    assert!(table.preflights.lock().unwrap().is_empty());
}

#[test]
fn header_authorization_requires_an_explicit_preflight_grant() {
    for (grant, want) in [("*", "denied"), ("Authorization", "yes")] {
        let (mut app,table)=start(site()
            .page(DOC,"text/html",r#"<p>pending</p><script>
              fetch('https://example.org:444/api',{headers:{authorization:'bearer'}})
                .then(r=>r.text()).catch(()=>'denied').then(v=>document.querySelector('p').textContent=v);
            </script>"#)
            .reply(&format!("OPTIONS {OTHER}"),204,&[("access-control-allow-origin","*"),("access-control-allow-headers",grant)],b"")
            .reply(OTHER,200,&[("access-control-allow-origin","*")],b"yes"));
        wait(&mut app, want);
        assert_eq!(table.preflights.lock().unwrap().len(), 1);
    }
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
fn same_origin_mode_and_preflight_refusals_never_send_an_upload() {
    let (mut app, table) = start(
        site()
            .page(
                DOC,
                "text/html",
                r#"<p id=x>before</p><script>
          const x=document.getElementById('x');
          const failed=p=>p.then(()=>0,e=>e instanceof TypeError?1:0);
          const cross='https://example.org:444/api';
          Promise.all([failed(fetch(cross,{mode:'same-origin'})),
             failed(fetch('http://example.org/api')),
             failed(fetch(cross,{method:'POST',body:new Blob(['no'],{type:'application/json'})})).then(a=>
                failed(fetch(cross,{method:'POST',body:new Blob(['no'],{type:'text/plain;name=x'})})).then(b=>a+b)),
             failed(fetch('api',{mode:'same-origin'}))]).then(a=>x.textContent=a.join(''));
          </script>"#,
            )
            .redirect(API, OTHER)
            .page(OTHER, "text/plain", "no"),
    );
    wait(&mut app, "1121");
    assert_eq!(table.sent().len(), 4);
    assert_eq!(table.preflights.lock().unwrap().len(), 2);
    assert!(table.methods.lock().unwrap().is_empty());
    assert!(table.posts.lock().unwrap().is_empty());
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
fn no_request_for_userinfo_or_other_schemes() {
    let (mut app, table) = start(site().page(
        DOC,
        "text/html",
        r#"<p id=x>before</p><script>
        const failed=p=>p.then(()=>0,e=>e instanceof TypeError?1:0);
        Promise.all([failed(fetch("https://user@example.org/news/api")),
            failed(fetch("data:text/plain,ok")),failed(fetch("javascript:0"))])
          .then(a=>document.getElementById("x").textContent=a.join(""));
    </script>"#,
    ));
    wait(&mut app, "111");
    assert_eq!(table.sent().len(), 1);
}

#[test]
fn redirect_error_checks_status_before_location_and_follow_stops_at_twenty() {
    let mut table = site()
        .page(
            DOC,
            "text/html",
            r#"<p id=x>before</p><script>
        const read=p=>p.then(r=>r.status+":"+r.redirected,e=>e.name);
        const xhr=path=>new Promise(done=>{
          const x=new XMLHttpRequest();
          x.open("GET",path);
          x.onload=()=>done(x.status);
          x.onerror=()=>done("failed");
          x.send();
        });
        Promise.all([read(fetch("api",{redirect:"error"})),read(fetch("api")),
          read(fetch("/1")),read(fetch("/0"))])
          .then(a=>Promise.all([a.join(" "),xhr("/1"),xhr("/0")]))
          .then(a=>document.getElementById("x").textContent=a.join(" "));
    </script>"#,
        )
        .reply(API, 302, &[], b"")
        .page("https://example.org/21", "text/plain", "ok");
    for i in 0..21 {
        table = table.redirect(&format!("https://example.org/{i}"), &format!("/{}", i + 1));
    }
    let (mut app, table) = start(table);
    wait(
        &mut app,
        "TypeError 302:false 200:true TypeError 200 failed",
    );
    assert_eq!(table.sent().len(), 1 + 2 + 4 * 21);
    assert_eq!(
        table
            .urls()
            .iter()
            .filter(|url| url.as_str() == "https://example.org/21")
            .count(),
        2
    );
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
            try {await fetch('https://example.org:444/api',{mode:'same-origin'})}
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

#[test]
fn script_post_resends_on_307_then_gets_on_303() {
    let (mut app, table) = start(
        site()
            .page(
                DOC,
                "text/html",
                r#"<p id=x>before</p><script>
    const payload=new Uint8Array([1,0,255,2]);
    fetch('api',{method:'post',body:payload.subarray(1,3)}).then(async r=>{
      document.querySelector('p').textContent=(await r.text())+r.redirected;
    }).catch(()=>document.querySelector('p').textContent='failed');
    payload[1]=99;
    </script>"#,
            )
            .reply(
                API,
                307,
                &[("location", ALT), ("set-cookie", "a=1; Secure; Path=/")],
                b"",
            )
            .reply(ALT, 303, &[("location", "/done")], b"")
            .page("https://example.org/done", "text/plain", "ok"),
    );
    wait(&mut app, "oktrue");
    assert_eq!(
        table.posts.lock().unwrap().as_slice(),
        [(API.into(), vec![0, 255]), (ALT.into(), vec![0, 255])]
    );
    assert_eq!(table.posted_types.lock().unwrap().as_slice(), ["", ""]);
    assert_eq!(
        table.sent(),
        [
            (DOC.into(), "".into()),
            (API.into(), "".into()),
            (ALT.into(), "a=1".into()),
            ("https://example.org/done".into(), "a=1".into())
        ]
    );
    for (_, ask) in table.asked.lock().unwrap().iter().skip(1) {
        assert!(ask.public && ask.deadline.is_some());
        assert_eq!(ask.limit, (4 << 20) - 2);
    }
}

#[test]
fn cors_even_across_ports_never_sends_or_keeps_cookies() {
    let (mut app, table) = start(
        site()
            .reply(
                DOC,
                200,
                &[
                    ("content-type", "text/html"),
                    ("set-cookie", "v=1; Secure; Path=/"),
                ],
                br#"<p>before</p><script>
    fetch("https://example.org:444/api",{method:"POST",body:"abc",credentials:"include"})
      .then(async r=>{const text=await r.text();return text+' '+await (await fetch("api")).text()})
      .then(t=>document.querySelector("p").textContent=t);
    </script>"#,
            )
            .reply(
                OTHER,
                200,
                &[
                    ("access-control-allow-origin", "https://example.org"),
                    ("set-cookie", "leak=yes; Secure; Path=/"),
                ],
                b"ok",
            )
            .page(API, "text/plain", "done"),
    );
    wait(&mut app, "ok done");
    assert_eq!(
        table.sent(),
        [
            (DOC.into(), "".into()),
            (OTHER.into(), "".into()),
            (API.into(), "v=1".into())
        ]
    );
    assert_eq!(
        table.origins.lock().unwrap().as_slice(),
        ["https://example.org"]
    );
    assert_eq!(
        table.posts.lock().unwrap().as_slice(),
        [(OTHER.into(), b"abc".to_vec())]
    );
    assert_eq!(
        table.posted_types.lock().unwrap().as_slice(),
        ["text/plain;charset=UTF-8"]
    );
}

#[test]
fn cors_checks_each_response_and_never_recovers_credentials() {
    let (mut app,table)=start(site().reply(DOC,200,&[("content-type","text/html"),("set-cookie","v=1; Secure; Path=/")],
    br#"<p>before</p><script>
    fetch("api").then(async r=>{document.querySelector("p").textContent=(await r.text())+r.redirected});
    </script>"#)
        .redirect(API,OTHER)
        .reply(OTHER,302,&[("access-control-allow-origin","*"),("location",ALT)],b"")
        .reply(ALT,200,&[("access-control-allow-origin","null")],b"ok"));
    wait(&mut app, "oktrue");
    assert_eq!(
        table.sent(),
        [
            (DOC.into(), "".into()),
            (API.into(), "v=1".into()),
            (OTHER.into(), "".into()),
            (ALT.into(), "".into())
        ]
    );
    assert_eq!(
        table.origins.lock().unwrap().as_slice(),
        ["https://example.org", "null"]
    );
}

#[test]
fn cors_refuses_missing_mismatched_or_ambiguous_access() {
    let (mut app, table) = start(
        site()
            .page(
                DOC,
                "text/html",
                r#"<p>before</p><script>
    const foreign="https://example.org:444/";
    const fails=path=>fetch(foreign+path).then(()=>0,e=>e instanceof TypeError?1:0);
    Promise.all([fails("api"),fails("wrong"),fails("two"),fails("list")])
        .then(a=>document.querySelector("p").textContent=a.join(''));
    </script>"#,
            )
            .redirect(OTHER, ALT)
            .reply(
                "https://example.org:444/wrong",
                200,
                &[("access-control-allow-origin", "https://example.org/")],
                b"x",
            )
            .reply(
                "https://example.org:444/two",
                200,
                &[
                    ("access-control-allow-origin", "*"),
                    ("access-control-allow-origin", "*"),
                ],
                b"x",
            )
            .reply(
                "https://example.org:444/list",
                200,
                &[("access-control-allow-origin", "https://example.org, *")],
                b"x",
            )
            .page(ALT, "text/plain", "wrong"),
    );
    wait(&mut app, "1111");
    assert_eq!(table.sent().len(), 5);
    assert!(!table.urls().iter().any(|u| u == ALT));
}

#[test]
fn csp_forces_same_origin_before_fetch_or_xhr_handoff() {
    for meta in [false, true] {
        let js = r#"<p>before</p><script>
        const target="https://example.org:444/api";
        let count=0;
        function denied(){document.querySelector("p").textContent=++count}
        fetch(target).catch(denied);
        fetch("api").catch(denied);
        const xhr=new XMLHttpRequest();
        xhr.open("POST",target);xhr.onerror=denied;xhr.send("x");
        </script>"#;
        let policy = "connect-src 'self'";
        let table = if meta {
            let prefix =
                r#"<meta http-equiv="Content-Security-Policy" content="connect-src 'self'">"#;
            site().page(DOC, "text/html", &format!("{prefix}{js}"))
        } else {
            site().reply(
                DOC,
                200,
                &[
                    ("content-type", "text/html"),
                    ("content-security-policy", policy),
                ],
                js.as_bytes(),
            )
        };
        let (mut app, table) = start(table.redirect(API, OTHER).reply(
            OTHER,
            200,
            &[("access-control-allow-origin", "*")],
            b"wrong",
        ));
        wait(&mut app, "3");
        assert_eq!(table.urls(), [DOC, API]);
    }
}

#[test]
fn post_redirects_recheck_mixed_content_preflight_and_error_mode() {
    let (mut app,table)=start(site().page(DOC,"text/html",r#"<p>before</p><script>
    const send=(path,mode)=>fetch(path,{method:"POST",redirect:mode,body:path==="/status"?"ok":new Blob(["{}"],{type:"application/json"})})
        .then(()=>0,e=>e instanceof TypeError?1:0);
    Promise.all([send("api"),send("/status"),send("/fail","error")])
        .then(a=>document.querySelector("p").textContent=a.join(''));
    </script>"#)
        .reply(API,307,&[("location",OTHER)],b"")
        .reply(ALT,308,&[("location","http://example.org/insecure")],b"")
        .reply("https://example.org/fail",302,&[],b"")
        .page(OTHER,"text/plain","wrong"));
    wait(&mut app, "111");
    assert_eq!(table.sent().len(), 5);
    assert_eq!(table.preflights.lock().unwrap().len(), 1);
    assert_eq!(
        table.origins.lock().unwrap().as_slice(),
        ["https://example.org"; 4]
    );
    assert_eq!(
        table.posted_types.lock().unwrap().as_slice(),
        [
            "application/json",
            "text/plain;charset=UTF-8",
            "application/json"
        ]
    );
}

#[test]
fn post_refuses_padded_media_labels_even_before_same_origin_requests() {
    let (mut app,table)=start(site().page(DOC,"text/html",r#"<p>before</p><script>
    const send=type=>fetch("api",{method:"POST",body:new Blob(["x"],{type})})
        .then(()=>0,e=>e instanceof TypeError?1:0);
    Promise.all([send(" text/plain"),send("text/plain ")]).then(result=>document.querySelector("p").textContent=result.join(''));
    </script>"#).page(API,"text/plain","wrong"));
    wait(&mut app, "11");
    assert_eq!(table.urls(), [DOC]);
}

#[test]
fn public_patch_checks_a_grant_before_sending_the_upload() {
    let (mut app, table) = start(site()
        .page(DOC,"text/html",r#"<p>before</p><script>
            fetch("https://example.org:444/api", {method:"PATCH",body:new Blob(["{}"],{type:"application/json"})})
              .then(r=>r.text()).then(v=>document.querySelector("p").textContent=v,()=>document.querySelector("p").textContent="denied");
        </script>"#)
        .reply(&format!("OPTIONS {OTHER}"),204,&[
            ("Access-Control-Allow-Origin","https://example.org"),
            ("Access-Control-Allow-Methods","PUT, PATCH"),
            ("Access-Control-Allow-Headers","X-Extra, Content-Type"),
        ],b"")
        .reply(OTHER,200,&[("access-control-allow-origin","*")],b"accepted"));
    wait(&mut app, "accepted");
    assert_eq!(table.urls(), [DOC, OTHER, OTHER]);
    let asked = table.asked.lock().unwrap();
    assert!(asked[1].1.deadline.is_some());
    assert_eq!(asked[1].1.deadline, asked[2].1.deadline);
}

#[test]
fn incomplete_or_ambiguous_grants_never_send_the_upload() {
    for (status, allow, method, header) in [
        (307, "*", "PATCH", "*"),
        (403, "*", "PATCH", "*"),
        (200, "null", "PATCH", "*"),
        (204, "*", "patch", "*"),
        (204, "*", "PUT", "*"),
        (204, "*", "PATCH, broken method", "*"),
        (204, "*", "PATCH", "Accept"),
        (204, "*", "*", "content-type,"),
    ] {
        let (mut app,table)=start(site()
            .page(DOC,"text/html",r#"<p>before</p><script>
            fetch("https://example.org:444/api",{method:"PATCH",body:new Blob(["x"],{type:"application/json"})})
                .catch(e=>document.querySelector("p").textContent=e.name);
            </script>"#)
            .reply(&format!("OPTIONS {OTHER}"),status,&[
                ("access-control-allow-origin",allow),
                ("access-control-allow-methods",method),
                ("access-control-allow-headers",header),
                ("location",ALT),
            ],b""));
        wait(&mut app, "TypeError");
        assert_eq!(table.urls(), [DOC, OTHER]);
        assert!(table.methods.lock().unwrap().is_empty());
    }
}

#[test]
fn cross_origin_redirect_reauthorizes_the_preserved_method() {
    use td_js_web::FetchMethod::Put;
    let (mut app, table) = start(
        site()
            .page(
                DOC,
                "text/html",
                r#"<p>before</p><script>
            fetch("https://example.org:444/api",{method:"PUT",body:"one"})
            .then(r=>r.text()).then(v=>document.querySelector("p").textContent=v);
        </script>"#,
            )
            .reply(
                &format!("OPTIONS {OTHER}"),
                204,
                &[
                    ("access-control-allow-origin", "*"),
                    ("access-control-allow-methods", "*"),
                ],
                b"",
            )
            .reply(
                OTHER,
                307,
                &[("access-control-allow-origin", "*"), ("location", API)],
                b"",
            )
            .reply(
                &format!("OPTIONS {API}"),
                200,
                &[
                    ("access-control-allow-origin", "null"),
                    ("access-control-allow-methods", "PUT"),
                ],
                b"",
            )
            .reply(
                API,
                200,
                &[("access-control-allow-origin", "null")],
                b"accepted",
            ),
    );
    wait(&mut app, "accepted");
    assert_eq!(table.urls(), [DOC, OTHER, OTHER, API, API]);
    assert_eq!(table.methods.lock().unwrap().as_slice(), [Put, Put]);
    assert_eq!(
        table.preflights.lock().unwrap().as_slice(),
        [(OTHER.into(), Put, false), (API.into(), Put, false)]
    );
    assert_eq!(
        table.origins.lock().unwrap().as_slice(),
        ["https://example.org", "https://example.org", "null", "null"]
    );
}

#[test]
fn see_other_drops_the_upload_and_head_stays_head() {
    use td_js_web::FetchMethod::{Delete, Head, Options};
    let (mut app, table) = start(
        site()
            .page(
                DOC,
                "text/html",
                r#"<p>before</p><script>
        fetch("api",{method:"DELETE",body:"x"}).then(async r=>{
            const value=await r.text();
            const h=await fetch("/head",{method:"HEAD"});
            const opt=await fetch("/head",{method:"OPTIONS"});
            document.querySelector("p").textContent=value+h.status+opt.status;
        });
        </script>"#,
            )
            .reply(API, 303, &[("location", ALT)], b"")
            .reply(ALT, 200, &[], b"answer")
            .reply(
                "https://example.org/head",
                303,
                &[("location", "/status2")],
                b"",
            )
            .reply("https://example.org/status2", 204, &[], b""),
    );
    wait(&mut app, "answer204204");
    assert_eq!(
        table.methods.lock().unwrap().as_slice(),
        [Delete, Head, Head, Options]
    );
    assert_eq!(
        table.posts.lock().unwrap().as_slice(),
        [(API.into(), b"x".to_vec())]
    );
    assert!(table.preflights.lock().unwrap().is_empty());
}

#[test]
fn url_search_params_use_the_simple_form_type_across_origins() {
    let (mut app, table) = start(
        site()
            .page(
                DOC,
                "text/html",
                r#"<p>before</p><script>
        const params=new URLSearchParams();
        params.append("word","one two");
        params.append("word","\u00e9+");
        fetch("https://example.org:444/api",{method:"POST",body:params})
           .then(r=>r.text()).then(value=>document.querySelector("p").textContent=value)
           .catch(()=>document.querySelector("p").textContent="denied");
        params.delete("word");
    </script>"#,
            )
            .reply(OTHER, 200, &[("access-control-allow-origin", "*")], b"ok"),
    );
    wait(&mut app, "ok");
    assert_eq!(table.urls(), [DOC, OTHER]);
    assert!(table.preflights.lock().unwrap().is_empty());
    assert_eq!(
        table.posts.lock().unwrap().as_slice(),
        [(OTHER.into(), b"word=one+two&word=%C3%A9%2B".to_vec())]
    );
    assert_eq!(
        table.posted_types.lock().unwrap().as_slice(),
        ["application/x-www-form-urlencoded;charset=UTF-8"]
    );
}
