//! document.cookie follows the final document URL, tab admission and jar.
use super::*;

const DOC: &str = "https://example.org/news/page";
const NEXT: &str = "https://example.org/news/next";
const REDIRECT: &str = "https://elsewhere.example/jump";

fn visit(app: &mut App, url: &str, want: &str) {
    app.open(url);
    settle(app);
    relaid(app);
    assert_eq!(page_text(app).trim(), want);
}

#[test]
fn cookie_list_outgrows_one_ordinary_line_on_the_page_and_the_next_request() {
    let table = Arc::new(
        site()
            .reply(
                DOC,
                200,
                &[
                    ("content-type", "text/html"),
                    ("set-cookie", "hidden=1; HttpOnly; Path=/news; Secure"),
                ],
                br#"<p id=x>before</p><script>
            const value='v'.repeat(4095);
            document.cookie='a='+value;
            document.cookie='b='+value;
            document.cookie='end=ok';
            document.getElementById('x').textContent=
                document.cookie==='a='+value+'; b='+value+'; end=ok'?'complete':'missing';
        </script>"#,
            )
            .page(NEXT, "text/plain", "done"),
    );
    let mut app = app_over(table.clone());
    app.script = true;
    visit(&mut app, DOC, "complete");
    visit(&mut app, NEXT, "done");
    let value = "v".repeat(4095);
    assert_eq!(
        table.sent().last().unwrap().1,
        format!("hidden=1; a={value}; b={value}; end=ok")
    );
}

#[test]
fn final_url_and_hidden_writes() {
    let table = Arc::new(
        site()
            .redirect(REDIRECT, DOC)
            .reply(
                DOC,
                200,
                &[
                    ("content-type", "text/html"),
                    ("set-cookie", "h=server; HttpOnly; Path=/news; Secure"),
                    ("set-cookie", "v=1; Path=/; SameSite=Strict; Secure"),
                    ("set-cookie", "z=2; Path=/else; Secure"),
                ],
                br#"<base href="https://elsewhere.example/"><p id=x>before</p><script>
        const x=document.getElementById('x');
        x.textContent=document.cookie;
        document.cookie='h=changed; Path=/news';
        document.cookie='h=; Path=/news; Max-Age=0';
        document.cookie='b=1; hTTpoNLy';
        document.cookie='a=ok; Secure';
        document.cookie='d=1; Domain=elsewhere.example';
        x.textContent+='|'+document.cookie;
    </script>"#,
            )
            .page(NEXT, "text/plain", "done"),
    );
    let mut app = app_over(table.clone());
    app.script = true;
    visit(&mut app, REDIRECT, "v=1|a=ok; v=1");
    visit(&mut app, NEXT, "done");
    assert_eq!(table.sent().last().unwrap().1, "h=server; a=ok; v=1");
}

#[test]
fn late_tasks_share_the_live_jar_and_clearing() {
    let table = Arc::new(site().page(
        DOC,
        "text/html",
        r#"<p id=x>before</p><script>
        const x=document.getElementById('x');
        document.cookie='a=1';
        x.textContent=document.cookie;
        x.addEventListener('click',()=>{
            if(document.cookie!=='') throw 1;
            document.cookie='v=2';
            setTimeout(()=>x.textContent=document.cookie,0);
        });
    </script>"#,
    ));
    let mut app = app_over(table);
    app.script = true;
    visit(&mut app, DOC, "a=1");
    key(&mut app, "C-S-Delete");
    let at = point(&app, 0, 1);
    app.click_at(at, 5000);
    for _ in 0..4 {
        drained(&app.renderer);
        app.poll(0);
    }
    assert_eq!(page_text(&app).trim(), "v=2");
}

#[test]
fn private_jar_and_site_switch() {
    let table = Arc::new(
        site()
            .page(
                DOC,
                "text/html",
                r#"<p id=x>off</p><script>
        document.getElementById('x').textContent=document.cookie||'empty';
        document.cookie='value=first; Path=/';
    </script>"#,
            )
            .page(
                NEXT,
                "text/html",
                r#"<p id=x>off</p><script>
        document.cookie='value=second; Path=/';
        document.getElementById('x').textContent=document.cookie;
    </script>"#,
            ),
    );
    let mut app = app_over(table);
    visit(&mut app, DOC, "off");
    app.script = true;
    visit(&mut app, DOC, "empty");
    key(&mut app, "C-S-p");
    visit(&mut app, DOC, "empty");
    visit(&mut app, NEXT, "value=second");
    key(&mut app, "C-S-p");
    visit(&mut app, DOC, "value=first");
    key(&mut app, "C-S-j");
    settle(&mut app);
    assert_eq!(page_text(&app).trim(), "off");
    key(&mut app, "C-S-p");
    visit(&mut app, DOC, "empty");
}

#[test]
fn script_cookie_persistence_and_protected_identity_survive_reopen() {
    let dir = td_fs::TempDir::new("td-web-script-profile").unwrap();
    let table = Arc::new(
        site()
            .reply(
                DOC,
                200,
                &[
                    ("content-type", "text/html"),
                    (
                        "set-cookie",
                        "server=1; HttpOnly; Secure; Max-Age=3600; Path=/",
                    ),
                ],
                br#"<p id=x>before</p><script>
            document.cookie='kept=ok; Max-Age=3600; Secure; Path=/';
            document.cookie='convert=ok; Max-Age=3600; Secure; Path=/';
            document.cookie='session=one; Path=/';
            document.cookie='server=2; Max-Age=0; Path=/';
            document.getElementById('x').textContent=document.cookie;
        </script>"#,
            )
            .page(
                NEXT,
                "text/html",
                r#"<p id=x>before</p><script>
            const x=document.getElementById('x');
            x.textContent=document.cookie;
            document.cookie='server=3; Path=/';
            if(document.cookie.includes('convert=ok')) document.cookie='convert=new; Path=/';
            document.cookie='kept=; Max-Age=0; Path=/';
            x.textContent+='|'+document.cookie;
        </script>"#,
            ),
    );
    let mut app = app_with_profile(table.clone(), &dir);
    app.script = true;
    visit(&mut app, DOC, "kept=ok; convert=ok; session=one");
    idle(&app);
    drop(app);
    let mut app = app_with_profile(table.clone(), &dir);
    app.script = true;
    visit(&mut app, NEXT, "kept=ok; convert=ok|convert=new");
    assert!(table.sent().last().unwrap().1.contains("server=1"));
    idle(&app);
    drop(app);
    let mut app = app_with_profile(table.clone(), &dir);
    app.script = true;
    visit(&mut app, NEXT, "|");
    assert_eq!(table.sent().last().unwrap().1, "server=1");
}

#[test]
fn secure_paths_prefixes_and_receivers() {
    const HTTP: &str = "http://example.org/news/plain";
    let table = Arc::new(
        site()
            .page(
                DOC,
                "text/html",
                r#"<p id=x>before</p><script>
        const descriptor=Object.getOwnPropertyDescriptor(Object.getPrototypeOf(document),'cookie');
        let bad=0;
        for(const f of [()=>descriptor.get.call({}),()=>descriptor.set.call(document.body,'x=1'),
           ()=>document.cookie=Symbol()]) {
            try{f()}catch(e){if(e instanceof TypeError)bad++}
        }
        document.cookie='__Host-no=v; Secure';
        document.cookie='__Host-ok=v; Secure; Path=/';
        document.cookie='z='+('x'.repeat(4096));
        document.cookie='long=x;'+('x'.repeat(9000));
        document.cookie='long=x;'+('é'.repeat(4090));
        document.getElementById('x').textContent=bad+':'+document.cookie;
        </script>"#,
            )
            .page(
                HTTP,
                "text/html",
                r#"<p id=x>before</p><script>
        document.cookie='secure=v; Secure';
        document.cookie='__Secure-no=v';
        document.cookie='__Host-ok=replace; Path=/';
        document.cookie='valid=ok; Path=/';
        document.getElementById('x').textContent=document.cookie;
        </script>"#,
            ),
    );
    let mut app = app_over(table);
    app.script = true;
    visit(&mut app, DOC, "3:__Host-ok=v");
    visit(&mut app, HTTP, "valid=ok");
    visit(&mut app, DOC, "3:__Host-ok=v; valid=ok");
}

#[test]
fn fetch_uses_the_same_jar_as_the_page() {
    let table = Arc::new(
        site()
            .page(
                DOC,
                "text/html",
                r#"<p id=x>before</p><script>
        document.cookie='fromPage=ok';
        fetch('next').then(()=>document.getElementById('x').textContent=document.cookie);
    </script>"#,
            )
            .reply(
                NEXT,
                200,
                &[
                    ("set-cookie", "v=1; Secure"),
                    ("set-cookie", "h=2; HttpOnly"),
                ],
                b"",
            ),
    );
    let mut app = app_over(table.clone());
    app.script = true;
    app.open(DOC);
    settle(&mut app);
    let deadline = Instant::now() + WAIT;
    while app.current.task.is_some() || app.current.doc.script.as_ref().unwrap().request.is_some() {
        assert!(Instant::now() < deadline);
        app.poll(0);
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(table.sent().last().unwrap().1, "fromPage=ok");
    assert_eq!(page_text(&app).trim(), "fromPage=ok; v=1");
}

#[test]
fn full_profile_retains_priority_and_accepts_later_writes() {
    let dir = td_fs::TempDir::new("td-web-script-cookie-pressure").unwrap();
    let bank = "https://other.example/";
    let table = Arc::new(
        site()
            .page(
                DOC,
                "text/html",
                r#"<p id=x>before</p><script>
            document.cookie='page=1; Secure; Path=/; Max-Age=3600';
            document.getElementById('x').textContent=document.cookie;
        </script>"#,
            )
            .page(NEXT, "text/plain", "done")
            .page(bank, "text/plain", "other"),
    );
    // The cookies' own store does not open, and the profile keeps them in its
    // smaller share: these do not fit it.
    std::fs::create_dir_all(dir.path().join("td-web/cookies.tdkv")).unwrap();
    let mut app = app_with_profile(table.clone(), &dir);
    app.script = true;
    let set = |url: &str, line: &str| {
        app.cookies.keep(
            &Url::parse(url).unwrap(),
            &[("set-cookie".into(), line.into())],
        )
    };
    set(bank, "protected=1; Secure; HttpOnly; Max-Age=3600");
    let value = "v".repeat(3900);
    for i in 0..9 {
        let lines: Vec<_> = (0..cookies::MAX_PER_SITE)
            .map(|j| ("set-cookie".into(), format!("k{j}={value}; Max-Age=3600")))
            .collect();
        app.cookies.keep(
            &Url::parse(&format!("https://s{i}.example/")).unwrap(),
            &lines,
        );
    }
    let kept = app.profile.as_ref().unwrap();
    let kept = kept.scan(&crate::profile::COOKIES, |rows| rows.count());
    assert!(kept < 9 * cookies::MAX_PER_SITE, "all {kept} fit");
    visit(&mut app, DOC, "page=1");
    app.cookies.owe();
    app.cookies.keep(
        &Url::parse(DOC).unwrap(),
        &[(
            "set-cookie".into(),
            "http=2; Secure; Path=/; Max-Age=3600".into(),
        )],
    );
    idle(&app);
    drop(app);
    let mut app = app_with_profile(table.clone(), &dir);
    visit(&mut app, NEXT, "done");
    assert_eq!(table.sent().last().unwrap().1, "page=1; http=2");
    visit(&mut app, bank, "other");
    assert_eq!(table.sent().last().unwrap().1, "protected=1");
}

#[test]
fn a_script_logout_only_rewrites_for_a_durable_cookie() {
    let dir = td_fs::TempDir::new("td-web-script-cookie-logout").unwrap();
    let table = Arc::new(
        site()
            .page(
                DOC,
                "text/html",
                r#"<p>first</p><script>
            document.cookie='tmp=1; Max-Age=3600';
            document.cookie='tmp=; Max-Age=0';
        </script>"#,
            )
            .page(
                NEXT,
                "text/html",
                "<p>second</p><script>document.cookie='s=; Max-Age=0; Path=/'</script>",
            ),
    );
    let mut app = app_with_profile(table, &dir);
    app.script = true;
    for value in ["prior-cookie", "current-cookie"] {
        app.cookies.keep(
            &Url::parse(DOC).unwrap(),
            &[(
                "set-cookie".into(),
                format!("s={value}; Max-Age=3600; Path=/"),
            )],
        );
    }
    let stored = |needle: &[u8]| {
        std::fs::read(dir.path().join("td-web/cookies.tdkv"))
            .unwrap()
            .windows(needle.len())
            .any(|s| s == needle)
    };
    assert!(stored(b"prior-cookie"));
    visit(&mut app, DOC, "first");
    assert!(stored(b"prior-cookie"));
    visit(&mut app, NEXT, "second");
    assert!(!stored(b"current-cookie"));
    assert!(!stored(b"prior-cookie"));
}

#[test]
fn a_terminated_page_flushes_completed_cookie_writes() {
    let dir = td_fs::TempDir::new("td-web-script-cookie-stop").unwrap();
    let table = Arc::new(
        site()
            .page(
                DOC,
                "text/html",
                r#"<p>before</p><script>
        document.cookie='saved=ok; Max-Age=3600; Path=/';
        while(true){}
    </script>"#,
            )
            .page(NEXT, "text/plain", "done"),
    );
    let mut app = app_with_profile(table.clone(), &dir);
    app.script = true;
    app.open(DOC);
    let mut header = app.cookies.header_buffer().unwrap();
    let url = Url::parse(DOC).unwrap();
    wait(&mut app, |app| {
        app.cookies.header(&url, Context::SameSite, &mut header);
        header.as_str() == "saved=ok"
    });
    key(&mut app, "Escape");
    assert!(app.loading.is_none());
    idle(&app);
    drained(&app.renderer);
    app.poll(0);
    drop(app);
    let mut app = app_with_profile(table.clone(), &dir);
    visit(&mut app, NEXT, "done");
    assert_eq!(table.sent().last().unwrap().1, "saved=ok");
}

/// The jar's whole number comes in by answers, is there after a restart,
/// and is sent; one site's is all of its own, and forgetting takes them.
#[test]
fn as_many_cookies_as_are_kept_last_past_a_restart() {
    let dir = td_fs::TempDir::new("td-web-many-cookies").unwrap();
    let hosts = cookies::MAX_COOKIES.div_ceil(cookies::MAX_PER_SITE);
    let host = |n: usize| format!("https://www.host{n}.example/");
    let mut table = Table::default();
    for n in 0..hosts {
        let set: Vec<String> = (0..cookies::MAX_PER_SITE)
            .take(cookies::MAX_COOKIES - n * cookies::MAX_PER_SITE)
            .map(|c| format!("c{c}={n}; Max-Age=3600"))
            .collect();
        let head: Vec<(&str, &str)> = std::iter::once(("content-type", "text/html"))
            .chain(set.iter().map(|line| ("set-cookie", line.as_str())))
            .collect();
        table = table.reply(&host(n), 200, &head, b"<p>set");
    }
    let table = Arc::new(table);
    let mut app = app_with_profile(table.clone(), &dir);
    for n in 0..hosts {
        app.open(&host(n));
        settle(&mut app);
    }
    assert!(!app.cookies.unkept_once(), "each is on the disk");
    drop(app);
    let mut app = app_with_profile(table.clone(), &dir);
    for n in [0, hosts - 2] {
        app.open(&host(n));
        settle(&mut app);
        let sent = table.sent().last().unwrap().1.clone();
        assert_eq!(sent.split("; ").count(), cookies::MAX_PER_SITE, "{n}");
        assert!(sent.contains(&format!("c179={n}")), "{sent}");
    }
    key(&mut app, "C-S-Delete");
    let said = app.message.clone().unwrap();
    assert!(said.contains("6000 cookies"), "{said}");
    drop(app);
    let mut app = app_with_profile(table.clone(), &dir);
    app.open(&host(0));
    settle(&mut app);
    assert_eq!(table.sent().last().unwrap().1, "");
}
