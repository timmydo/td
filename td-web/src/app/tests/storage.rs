//! Storage follows the final document origin and the tab (DESIGN.md §6).
use super::*;

const FIRST: &str = "https://example.org/counter";
const SECOND: &str = "https://other.example/counter";
const REDIRECT: &str = "https://other.example/jump";
const COUNTER: &str = r#"<p id=x>off</p><script>
    const count=area=>area.n=Number(area.n||0)+1;
    document.getElementById('x').textContent=count(localStorage)+'/'+count(sessionStorage);
</script>"#;

fn counters() -> Table {
    site()
        .page(FIRST, "text/html", COUNTER)
        .page(SECOND, "text/html", COUNTER)
        .redirect(REDIRECT, FIRST)
}
fn browser() -> App {
    let mut app = app_over(Arc::new(counters()));
    app.script = true;
    app
}
fn visit(app: &mut App, url: &str, want: &str) {
    app.open(url);
    settle(app);
    relaid(app);
    assert_eq!(page_text(app).trim(), want, "{url}");
}

#[test]
fn reload_redirect_and_other_origins() {
    let mut app = browser();
    visit(&mut app, FIRST, "1/1");
    visit(&mut app, SECOND, "1/1");
    visit(&mut app, REDIRECT, "2/2");
    key(&mut app, "C-r");
    settle(&mut app);
    assert_eq!(page_text(&app).trim(), "3/3");
}

#[test]
fn parking_keeps_the_tab_but_reopening_starts_empty() {
    let mut app = browser();
    visit(&mut app, FIRST, "1/1");
    key(&mut app, "C-t");
    visit(&mut app, FIRST, "2/1");
    visit(&mut app, FIRST, "3/2");
    key(&mut app, "C-1");
    settle(&mut app);
    visit(&mut app, FIRST, "4/2");
    app.close_tab_at(1);
    key(&mut app, "C-S-t");
    settle(&mut app);
    assert_eq!(page_text(&app).trim(), "5/1");
    key(&mut app, "C-w");
    key(&mut app, "C-S-t");
    settle(&mut app);
    assert_eq!(page_text(&app).trim(), "6/1");
}

#[test]
fn private_windows_and_clearing_both_scopes() {
    let mut app = browser();
    visit(&mut app, FIRST, "1/1");
    visit(&mut app, FIRST, "2/2");
    key(&mut app, "C-S-p");
    visit(&mut app, FIRST, "1/1");
    key(&mut app, "C-S-p");
    visit(&mut app, FIRST, "3/1");
    key(&mut app, "C-S-p");
    visit(&mut app, FIRST, "1/1");
    key(&mut app, "C-S-Delete");
    visit(&mut app, FIRST, "1/1");
    key(&mut app, "C-S-p");
    visit(&mut app, FIRST, "1/1");
}

#[test]
fn clearing_precedes_the_next_dispatch_on_the_same_page() {
    let mut app = app_over(Arc::new(site().page(
        FIRST,
        "text/html",
        r#"
        <p id=x>before</p><script>
          localStorage.a=sessionStorage.a='old';
          document.getElementById('x').addEventListener('click',()=>{
            if(localStorage.length||sessionStorage.length)throw 1;
            sessionStorage.a='new';
            setTimeout(()=>document.getElementById('x').textContent=sessionStorage.a,0);
          });
        </script>"#,
    )));
    app.script = true;
    visit(&mut app, FIRST, "before");
    key(&mut app, "C-S-Delete");
    assert_eq!(app.status_text(), "forgot Web Storage");
    app.click_at(point(&app, 0, 1), 5000);
    for _ in 0..4 {
        drained(&app.renderer);
        app.poll(0);
    }
    assert_eq!(page_text(&app).trim(), "new");
}

#[test]
fn private_last_tab_and_script_off() {
    let mut app = browser();
    app.script = false;
    visit(&mut app, FIRST, "off");
    assert!(app.tab.is_none());
    app.script = true;
    key(&mut app, "C-S-p");
    visit(&mut app, FIRST, "1/1");
    key(&mut app, "C-w");
    assert!(app.quit && app.tab.is_none());
}

#[test]
fn external_scripts_use_the_document_origin_even_with_a_foreign_base() {
    const EXTERNAL: &str = r#"<base href="https://other.example/">
        <p id=x>off</p><script src="https://example.org/state.js"></script>
        <script>document.getElementById('x').textContent=localStorage.n+'/'+sessionStorage.n</script>"#;
    let mut app = app_over(Arc::new(
        site()
            .page(FIRST, "text/html", EXTERNAL)
            .page(
                "https://example.org/state.js",
                "text/javascript",
                "localStorage.n='7';sessionStorage.n='9'",
            )
            .page("https://example.org/read", "text/html", COUNTER)
            .page(SECOND, "text/html", COUNTER),
    ));
    app.script = true;
    visit(&mut app, FIRST, "7/9");
    visit(&mut app, SECOND, "1/1");
    visit(&mut app, "https://example.org/read", "8/10");
}

#[test]
fn evicted_tabs_keep_storage_and_source_tabs_need_no_grant() {
    let mut app = browser();
    visit(&mut app, FIRST, "1/1");
    key(&mut app, "C-t");
    assert!(app.evict_kept(usize::MAX));
    key(&mut app, "C-1");
    settle(&mut app);
    assert_eq!(page_text(&app).trim(), "2/2");
    key(&mut app, "C-u");
    settle(&mut app);
    assert!(app.current.doc.source);
    assert!(app.tab.is_none());
    key(&mut app, "C-r");
    settle(&mut app);
    assert!(app.tab.is_none());
}

#[test]
fn clear_status_counts_cookies_with_storage() {
    let one = [("content-type", "text/plain"), ("set-cookie", "o=1")];
    let table = Arc::new(cookie_sites().reply("https://example.org/one", 200, &one, b"one"));
    let mut app = app_over(table);
    app.script = true;
    typed(&mut app, "example.org/one");
    key(&mut app, "C-S-Delete");
    assert_eq!(app.status_text(), "forgot 1 cookie and Web Storage");
    typed(&mut app, "example.org/");
    key(&mut app, "C-S-Delete");
    assert_eq!(app.status_text(), "forgot 2 cookies and Web Storage");
}

#[test]
fn database_grants_follow_the_document_and_forget_both_scopes() {
    let counter = r#"<p id=x>off</p><script>
    const r=indexedDB.open('counter');
    r.onupgradeneeded=()=>r.result.createObjectStore("s");
    r.onsuccess=()=>{
        const t=r.result.transaction("s","readwrite"),s=t.objectStore("s");
        let n;
        s.get("count").onsuccess=e=>{
            n=1+(e.target.result||0);
            s.put(n,"count");
        };
        t.oncomplete=()=>document.getElementById('x').textContent=n;
    };
    </script>"#;
    let dir = td_fs::TempDir::new("td-web-indexed").unwrap();
    const DELETE: &str = "https://example.org/delete";
    let pages = Arc::new(
        site()
            .page(FIRST, "text/html", counter)
            .page(SECOND, "text/html", counter)
            .page(DELETE,"text/html",r#"<p id=x>wait</p><script>indexedDB.deleteDatabase("counter").onsuccess=()=>document.getElementById("x").textContent="done"</script>"#)
            .redirect(REDIRECT, FIRST),
    );
    let mut app = app_with_profile(pages.clone(), &dir);
    visit(&mut app, FIRST, "off");
    app.script = true;
    let check = |app: &mut App, url: &str, expected: &str| {
        app.open(url);
        settle(app);
        let until = std::time::Instant::now() + WAIT;
        loop {
            app.poll(0);
            if app.current.task.is_none()
                && app.current.relayout.is_none()
                && app.timer_wait().is_none()
            {
                break;
            }
            assert!(std::time::Instant::now() < until);
            std::thread::yield_now();
        }
        assert_eq!(page_text(app).trim(), expected);
    };
    check(&mut app, FIRST, "1");
    check(&mut app, SECOND, "1");
    check(&mut app, REDIRECT, "2");
    drop(app);
    let mut app = app_with_profile(pages.clone(), &dir);
    app.script = true;
    check(&mut app, FIRST, "3");
    let image = kept_databases(app.profile.as_ref().unwrap(), "https://example.org");
    assert_eq!(image.get(4..12), Some(1u64.to_le_bytes().as_slice()));
    check(&mut app, DELETE, "done");
    drop(app);
    let mut app = app_with_profile(pages.clone(), &dir);
    app.script = true;
    check(&mut app, FIRST, "1");
    check(&mut app, SECOND, "2");
    key(&mut app, "C-S-p");
    check(&mut app, FIRST, "1");
    key(&mut app, "C-S-Delete");
    check(&mut app, FIRST, "1");
    key(&mut app, "C-S-p");
    check(&mut app, FIRST, "1");
    drop(app);
    let mut app = app_with_profile(pages, &dir);
    app.script = true;
    check(&mut app, FIRST, "2");
    check(&mut app, SECOND, "1");
}

#[test]
fn site_controls_clear_only_the_final_origin_after_confirmation() {
    let mut a = browser();
    visit(&mut a, SECOND, "1/1");
    visit(&mut a, REDIRECT, "1/1");
    key(&mut a, "C-i");
    let frame = framed_text(&mut a);
    assert!(
        frame.contains("https://example.org") && frame.contains("Clear site storage"),
        "{frame}"
    );
    key(&mut a, "Up");
    key(&mut a, "Up");
    key(&mut a, "Return");
    assert!(framed_text(&mut a).contains("IndexedDB"));
    key(&mut a, "Return");
    visit(&mut a, FIRST, "2/2");
    for k in ["C-i", "Up", "Up", "Return", "Down", "Return"] {
        key(&mut a, k)
    }
    assert!(a.status_text().contains("storage cleared"));
    visit(&mut a, FIRST, "1/1");
    visit(&mut a, SECOND, "2/2");
}

#[test]
fn site_controls_honour_the_no_script_switch() {
    let mut a = browser();
    visit(&mut a, FIRST, "1/1");
    key(&mut a, "C-i");
    key(&mut a, "Return");
    settle(&mut a);
    assert_eq!(page_text(&a).trim(), "off");
    key(&mut a, "C-i");
    assert!(framed_text(&mut a).contains("Allow JavaScript"));
    key(&mut a, "Escape");
    a.script = false;
    key(&mut a, "C-i");
    assert!(framed_text(&mut a).contains("JavaScript disabled"));
}

/// What `origin` keeps, as a page reads it.
fn kept_databases(profile: &crate::profile::Profile, origin: &str) -> Vec<u8> {
    let budget = td_alloc::Budget::new(16 << 20).unwrap();
    let mut out = td_alloc::BudgetVec::new(&budget).unwrap();
    let origins = profile.origins().unwrap();
    origins.held().read(origin, &mut out).unwrap();
    out.to_vec()
}

#[test]
fn site_storage_removes_only_the_selected_modes_databases() {
    let dir = td_fs::TempDir::new("td-web-site-clear").unwrap();
    let mut a = app_with_profile(Arc::new(site()), &dir);
    let profile = a.profile.as_ref().unwrap().try_clone().unwrap();
    let here = "https://example.org";
    let there = "https://example.org:8443";
    for (origin, image) in [(here, b"here".as_slice()), (there, b"there")] {
        let mut held = profile.origins().unwrap().held();
        assert_eq!(held.write(origin, image), crate::origins::Kept::Yes);
    }
    for private in [true, false] {
        key(&mut a, "C-S-p");
        assert_eq!(a.private, private);
        typed(&mut a, "example.org/");
        a.open_site(Some(menu::Clear::Storage));
        key(&mut a, "Down");
        key(&mut a, "Return");
        assert_eq!(!kept_databases(&profile, here).is_empty(), private);
        assert_eq!(kept_databases(&profile, there), b"there");
    }
}

#[test]
fn site_clear_reaches_parked_tabs_of_that_origin() {
    let mut a = browser();
    visit(&mut a, FIRST, "1/1");
    key(&mut a, "C-t");
    visit(&mut a, FIRST, "2/1");
    a.open_site(Some(menu::Clear::Storage));
    key(&mut a, "Down");
    key(&mut a, "Return");
    key(&mut a, "C-1");
    settle(&mut a);
    visit(&mut a, FIRST, "1/1");
}

#[test]
fn site_confirmation_fits_and_forgets_deleted_database_bytes() {
    let dir = td_fs::TempDir::new("td-web-removed-db").unwrap();
    let mut a = app_with_profile(Arc::new(site()), &dir);
    typed(&mut a, "example.org/");
    let profile = a.profile.as_ref().unwrap().try_clone().unwrap();
    let origins = profile.origins().unwrap();
    let marker = b"old-database-contents";
    for (origin, image) in [
        ("https://other.example", [0; 2048].as_slice()),
        ("https://example.org", marker),
    ] {
        assert_eq!(
            origins.held().write(origin, image),
            crate::origins::Kept::Yes
        );
    }
    origins.finish();
    let on_disk = || {
        let sites = dir.path().join("td-web").join(crate::origins::DIRECTORY);
        let files = std::fs::read_dir(sites).unwrap();
        let held: Vec<Vec<u8>> = files
            .map(|file| std::fs::read(file.unwrap().path()).unwrap())
            .collect();
        assert!(!held.is_empty(), "the other's stays");
        held.iter()
            .any(|file| file.windows(marker.len()).any(|s| s == marker))
    };
    assert!(on_disk());
    a.input(
        Input::Resize(Surface::new(240, 480, Scale::new(1).unwrap()).unwrap()),
        &mut Board::default(),
    );
    relaid(&mut a);
    a.open_site(Some(menu::Clear::Storage));
    let frame = framed_text(&mut a);
    for part in [
        "Web Storage",
        "IndexedDB",
        "Cookies stay.",
        "https://example.org",
    ] {
        assert!(frame.contains(part), "{frame}");
    }
    key(&mut a, "Down");
    key(&mut a, "Return");
    assert!(!on_disk());
}

#[test]
fn settings_lead_to_confirmed_exact_host_cookie_removal() {
    let dir = td_fs::TempDir::new("td-web-cookie-controls").unwrap();
    let mut a = app_with_profile(Arc::new(site()), &dir);
    typed(&mut a, "example.org/");
    let here = Url::parse("https://example.org/").unwrap();
    let sub = Url::parse("https://sub.example.org/").unwrap();
    for url in [&here, &sub] {
        a.cookies.keep(
            url,
            &[("set-cookie".into(), "n=1; HttpOnly; Max-Age=3600".into())],
        );
    }
    key(&mut a, "C-,");
    let text = framed_text(&mut a);
    assert!(
        text.contains("Settings") && text.contains("Site information"),
        "{text}"
    );
    key(&mut a, "Return");
    for chord in ["Up", "Up", "Up", "Return"] {
        key(&mut a, chord);
    }
    assert!(framed_text(&mut a).contains("Clear cookies"));
    key(&mut a, "Return");
    let mut header = a.cookies.header_buffer().unwrap();
    a.cookies.header(&here, Context::SameSite, &mut header);
    assert_eq!(header.as_str(), "n=1");
    for chord in ["C-i", "Up", "Up", "Up", "Return", "Down", "Return"] {
        key(&mut a, chord);
    }
    a.cookies.header(&here, Context::SameSite, &mut header);
    assert!(header.as_str().is_empty());
    a.cookies.header(&sub, Context::SameSite, &mut header);
    assert_eq!(header.as_str(), "n=1");
    assert_eq!(
        a.profile
            .as_ref()
            .unwrap()
            .scan(&profile::COOKIES, |rows| rows.count()),
        1
    );
}

/// What the disk does not delete is not said to be cleared, for one site or
/// for all; the page's own deletion of it is refused.
#[test]
fn a_disk_that_keeps_what_is_cleared_is_said() {
    let dir = td_fs::TempDir::new("td-web-stuck").unwrap();
    let mut a = app_with_profile(Arc::new(site()), &dir);
    typed(&mut a, "example.org/");
    let profile = a.profile.as_ref().unwrap().try_clone().unwrap();
    let origins = profile.origins().unwrap();
    let here = "https://example.org";
    let written = origins.held().write(here, b"kept");
    assert_eq!(written, crate::origins::Kept::Yes);
    origins.stick(here);
    a.open_site(Some(menu::Clear::Storage));
    key(&mut a, "Down");
    key(&mut a, "Return");
    let said = a.message.clone().unwrap();
    assert!(said.contains("refused to delete"), "{said}");
    key(&mut a, "C-S-Delete");
    let said = a.message.clone().unwrap();
    assert!(said.contains("refused to delete"), "{said}");
    assert_eq!(kept_databases(&profile, here), b"");
}

/// A closed tab's site may be let go for room by the very next page that
/// writes, not only by the one after it.
#[test]
fn a_closed_tab_protects_its_site_no_longer() {
    let dir = td_fs::TempDir::new("td-web-closed").unwrap();
    let mut a = app_with_profile(Arc::new(counters()), &dir);
    a.script = true;
    visit(&mut a, FIRST, "1/1");
    key(&mut a, "C-t");
    visit(&mut a, SECOND, "1/1");
    let profile = a.profile.as_ref().unwrap().try_clone().unwrap();
    let origins = profile.origins().unwrap();
    let origin = |address: &str| {
        let url = td_url::Url::parse(address).unwrap();
        url.origin().to_owned()
    };
    assert!(origins.has_open(&origin(FIRST)) && origins.has_open(&origin(SECOND)));
    key(&mut a, "C-1");
    key(&mut a, "C-w");
    settle(&mut a);
    let mut tab = None;
    let grant = a
        .storage
        .grant(&a.window_budget, &mut tab, &a.cookies, Instant::now())
        .unwrap();
    let seen = grant.with(|_, _| {
        Some((
            origins.has_open(&origin(FIRST)),
            origins.has_open(&origin(SECOND)),
        ))
    });
    assert_eq!(seen, Some((false, true)));
}

/// A site's databases at their whole size, past what all sites together
/// had, are kept by a page and read by one after a restart.
#[test]
fn eight_mebibytes_of_a_sites_databases_last_past_a_restart() {
    let dir = td_fs::TempDir::new("td-web-large-site").unwrap();
    let page = |script: &str| {
        format!("<p id=x>off</p><script>const x=document.getElementById('x');{script}</script>")
    };
    // Four of a million characters, two bytes each: all but the last of it.
    let write = page(
        r#"let left=4;
        for(const name of ["a","b","c","d"]) {
            const r=indexedDB.open(name);
            r.onupgradeneeded=()=>r.result.createObjectStore("s").put("w".repeat(1000000),1);
            r.onsuccess=()=>{if(--left===0)x.textContent="kept";};
            r.onerror=()=>x.textContent="refused "+name;
        }"#,
    );
    let read = page(
        r#"let sum=0,left=4;
        for(const name of ["a","b","c","d"]) {
            const r=indexedDB.open(name);
            r.onsuccess=()=>r.result.transaction("s").objectStore("s").get(1).onsuccess=
                e=>{sum+=e.target.result.length;if(--left===0)x.textContent=sum;};
        }"#,
    );
    let (writes, reads) = ("https://example.org/write", "https://example.org/read");
    let table = Arc::new(
        site()
            .page(writes, "text/html", &write)
            .page(reads, "text/html", &read),
    );
    for (url, want) in [(writes, "kept"), (reads, "4000000")] {
        let mut a = app_with_profile(table.clone(), &dir);
        a.script = true;
        a.open(url);
        let end = Instant::now() + WAIT;
        while a.loading.is_some() || page_text(&a).trim() == "off" {
            assert!(Instant::now() < end, "the databases did not answer");
            a.poll(0);
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(page_text(&a).trim(), want);
    }
}
