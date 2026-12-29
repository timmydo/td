use super::*;
#[derive(Default)]
struct Site {
    cancelled: bool,
    no_history: bool,
}
impl Host for Site {
    fn allow_compile_strings(&self) -> bool {
        false
    }
    fn random_u64(&mut self) -> u64 {
        40
    }
    fn print(&mut self, _: StrView<'_>) {}
    fn wall_time_ms(&mut self) -> i64 {
        0
    }
    fn now(&mut self) -> u64 {
        0
    }
    fn deadline(&self) -> Option<u64> {
        None
    }
    fn cancelled(&self) -> bool {
        self.cancelled
    }
}
impl PageHost for Site {
    fn has_history(&self) -> bool {
        !self.no_history
    }
    fn initial_fragment(&self) -> Option<&str> {
        Some("old id")
    }
}

#[test]
fn address_storage_history_errors_are_uncatchable() {
    let long = format!("https://app.test/{}/page", "p".repeat(12000));
    let with_base = format!("<base href='{long}'>");
    let results = [
        ("", long.as_str(), "location.assign('next')"),
        (
            with_base.as_str(),
            "https://app.test/page",
            "location.replace('next')",
        ),
        ("", long.as_str(), "history.pushState(null,'','/short')"),
    ]
    .map(|(markup, url, op)| {
        let b = Budget::new(32 << 20).unwrap();
        // Isolate history's scratch so the engine can still run the catch.
        let history = b.child(512 << 10).unwrap();
        let limits = ParseLimits::default();
        let (doc, _) = parse_with_options(markup, limits, &b, ParseOptions { scripting: true });
        let mut host = Site::default();
        let grants = Grants {
            address: Some(td_alloc::BudgetString::copy(&history, url).unwrap()),
            ..Grants::default()
        };
        let mut page = Page::new_inner(
            doc.unwrap(),
            limits,
            EngineOptions {
                print: false,
                hash_key: [31, 17],
                verify: false,
                stress: false,
            },
            &mut host,
            grants,
        )
        .unwrap();
        let _hold = history
            .charge(history.limit() - history.used() - 2048)
            .unwrap();
        let src = format!("try{{{op}}}catch(e){{}}");
        let result = page.run_script(&mut host, src.as_bytes(), u64::MAX);
        let h = page.dom.history.as_mut().unwrap();
        assert!(h.take_navigation().is_none());
        assert_eq!(h.state().unwrap().revision, 0);
        result
    });
    assert_eq!(results, [Err(Termination::OutOfMemory); 3]);
}

fn start(src: &str) -> (Site, Storage, StoredSession) {
    start_on(src, false, true)
}

fn start_on(src: &str, isolated: bool, grant: bool) -> (Site, Storage, StoredSession) {
    let link = isolated.then_some(crate::isolate::Link {
        key: LOCATION_KEY,
        call: super::isolate::relay,
    });
    start_link(src, link, grant)
}

fn start_link(
    src: &str,
    link: Option<crate::isolate::Link>,
    grant: bool,
) -> (Site, Storage, StoredSession) {
    let mut site = Site {
        no_history: !grant,
        ..Site::default()
    };
    let b = Budget::new(32 << 20).unwrap();
    let mut store = Storage::new(&b).unwrap();
    let mut queue = Session::prepare_scripts(src, &b, &mut site, false, "https://app.test/a/home")
        .unwrap()
        .unwrap();
    if let Some(link) = link {
        queue.isolate(link);
    }
    let page = store
        .start(
            "https://app.test",
            3,
            queue,
            EngineOptions {
                print: false,
                hash_key: [17, 20],
                verify: true,
                stress: false,
            },
            &mut site,
        )
        .unwrap()
        .unwrap();
    (site, store, page)
}

const LOCATION_KEY: u64 = 0x4c4f43;

fn both(mut run: impl FnMut(bool)) {
    run(false);
    run(true);
    super::isolate::release(LOCATION_KEY);
}

#[test]
fn long_browser_address_in_location_assign() {
    both(|isolated| {
        let (_, _, mut page) = start_on(
            r#"<script>
            const url="https://app.test/"+"a".repeat(65536-17);
            location.assign(url);
            try{location.assign(url+"x");throw 1}catch(e){if(!(e instanceof TypeError))throw e}
            </script>"#,
            isolated,
            true,
        );
        assert_eq!(page.errors(), 0);
        let navigation = page.take_navigation().unwrap();
        assert_eq!(navigation.url.len(), 65536);
        assert_eq!(navigation.kind, crate::NavigationKind::Assign);
    });
}

#[test]
fn location_assign_and_replace_are_local_for_fragments() {
    both(|isolated| {
        let (mut host, mut store, mut page) = start_on(
            r##"<script>
            history.replaceState("first","","#first");
            history.pushState("second","","#second");
            history.back();
            let n=0;
            onhashchange=e=>{
                if(!e.isTrusted || e.newURL!==location.href) throw 1;
                if(++n===1) {
                    if(history.state!=="first") throw 2;
                    location.replace("#other id");
                } else if(n===2) {
                    if(location.hash!=="#other%20id" || history.length!==2 || history.state!==null)throw 3;
                    history.forward();
                } else if(n===3) {
                    if(history.state!=="second") throw 4;
                    location.assign("#third");
                }
            };
            </script>"##,
            isolated,
            true,
        );
        for (entry, length, hash) in [
            (0, 2, "first"),
            (0, 2, "other%20id"),
            (1, 2, "second"),
            (2, 3, "third"),
        ] {
            assert!(page.run_due_timer(&mut store, &mut host).unwrap());
            assert_eq!(page.errors(), 0, "{isolated} {hash}");
            let h = page.history().unwrap();
            assert_eq!(h.entry, entry);
            assert_eq!(h.back + h.forward + 1, length);
            assert_eq!(h.url, format!("https://app.test/a/home#{hash}"));
            assert_eq!(h.fragment_entry, matches!(entry, 2) || hash == "other%20id");
        }
    });
}

#[test]
fn location_setters_share_local_history_and_reject_invalid_inputs() {
    both(|isolated| {
        let (mut host, mut store, mut page) = start_on(
            r##"<script>
            const loc=location;
            for(const text of ["javascript:alert(1)","data:text/html,test","file:///a","https://name@host/x",
                 "ftp://example.org/x","x".repeat(65537),"☀".repeat(22000)]) {
                try{loc.assign(text);throw 1}catch(e){if(!(e instanceof TypeError))throw e}
            }
            for(const fail of [()=>loc.assign(),()=>loc.replace(),()=>loc.assign.call({},"/"),
               ()=>loc.reload.call({}),()=>Reflect.set(loc,"href","/",{}),
               ()=>Reflect.set(window,"location","/",{}),()=>Reflect.set(document,"location","/",{})]) {
                try{fail();throw 2}catch(e){if(!(e instanceof TypeError))throw e}
            }
            location.href="#one";
            onhashchange=()=>{
                if(location.hash==="#one") window.location="#two";
                else if(location.hash==="#two") document.location="#three";
                if(window.location!==loc || document.location!==loc)throw 3;
            };
            </script>"##,
            isolated,
            true,
        );
        assert_eq!(page.errors(), 0, "{isolated}");
        assert!(page.take_navigation().is_none());
        for hash in ["one", "two", "three"] {
            assert!(page.run_due_timer(&mut store, &mut host).unwrap());
            assert_eq!(page.errors(), 0, "{hash}");
            assert_eq!(
                page.history().unwrap().url,
                format!("https://app.test/a/home#{hash}")
            );
        }
    })
}

#[test]
fn location_without_get_history_remains_read_only() {
    both(|isolated| {
        let (_, _, mut page) = start_on(
            r#"<script>
        if("history" in window || "assign" in location || "replace" in location || "reload" in location)throw 1;
        if(Reflect.set(location,"href","/next") || Reflect.set(window,"location","/next") ||
           Reflect.set(document,"location","/next") || location.href!=="https://app.test/a/home")throw 2;
        </script>"#,
            isolated,
            false,
        );
        assert_eq!(page.errors(), 0);
        assert!(page.history().is_none());
        assert!(page.take_navigation().is_none());
    });
}

#[test]
fn location_intents_are_canonical_and_drained_once() {
    use crate::NavigationKind::{Assign, Reload, Replace};
    for (script, kind, want) in [
        (
            "location.href='../X Y?q#é'",
            Assign,
            "https://app.test/X%20Y?q#%C3%A9",
        ),
        (
            "window.location='?p=1'",
            Assign,
            "https://app.test/assets/?p=1",
        ),
        (
            "document.location='//EXAMPLE.org:443/z'",
            Assign,
            "https://example.org/z",
        ),
        (
            "location.assign('http://OTHER.org:80/x')",
            Assign,
            "http://other.org/x",
        ),
        (
            "location.replace('#id')",
            Replace,
            "https://app.test/assets/#id",
        ),
        (
            "location.href='/x';location.reload()",
            Reload,
            "https://app.test/a/home#old%20id",
        ),
        (
            "history.pushState(1,'','/route#now');location.reload()",
            Reload,
            "https://app.test/route#now",
        ),
        (
            "location.assign('next');document.querySelector('base').remove()",
            Assign,
            "https://app.test/assets/next",
        ),
    ] {
        both(|isolated| {
            let html = format!("<base href=/assets/><script>{script}</script>");
            let (_, _, mut page) = start_on(&html, isolated, true);
            assert_eq!(page.errors(), 0, "{script}");
            let intent = page.take_navigation().unwrap();
            assert_eq!(intent.kind, kind, "{script}");
            assert_eq!(intent.url.as_str(), want, "{script}");
            assert!(page.take_navigation().is_none());
        });
    }
}

#[test]
fn location_obeys_last_request_in_mixed_local_and_remote_turns() {
    both(|isolated| {
        let (mut host, mut store, mut page) = start_on(
            r##"<script>
            history.pushState(3,"","/next");
            history.back();
            location.hash="stale";
            location.assign("/first");
            location.replace("last");
            setTimeout(()=>{location.reload();location="#local"},0);
            onhashchange=()=>{if(location.hash==="#local"){location.href="/never";history.back()}};
            onpopstate=()=>{location.assign("/other");history.replaceState(4,"","/safe")};
        </script>"##,
            isolated,
            true,
        );
        assert_eq!(page.errors(), 0);
        let intent = page.take_navigation().unwrap();
        assert_eq!(intent.kind, crate::NavigationKind::Replace);
        assert_eq!(intent.url.as_str(), "https://app.test/last");
        for url in ["/next", "/next#local", "/safe"] {
            assert!(page.run_due_timer(&mut store, &mut host).unwrap(), "{url}");
            assert_eq!(page.errors(), 0);
            assert!(page.take_navigation().is_none());
            assert_eq!(
                page.history().unwrap().url,
                format!("https://app.test{url}")
            );
        }
        assert!(!page.run_due_timer(&mut store, &mut host).unwrap());
    });
}

#[test]
fn location_cannot_be_granted_or_populated_by_a_site_message() {
    use crate::isolate::Link;
    thread_local! { static PROBES: std::cell::Cell<usize> = const {std::cell::Cell::new(0)}; }
    for grant in [false, true] {
        let link = Link {
            key: LOCATION_KEY + u64::from(grant),
            call: |key, msg, service| {
                super::isolate::relay(key, msg, &mut |req, out| {
                    if req.ends_with(b"navigation-probe") {
                        // Bypass all JavaScript wrappers by issuing the binding directly.
                        let invalid = if key == LOCATION_KEY { 8 } else { 2 }; // type error or false
                        for (op, url) in [
                            ("assign", "javascript:bad()"),
                            ("locationReplace", "https://user@host/"),
                            ("push", "https://app.test/x#raw fragment"),
                            ("replace", "https://app.test/x#raw fragment"),
                        ] {
                            let mut bytes = b"B\x01\x03".to_vec();
                            for field in ["history", op, url] {
                                bytes.push(2);
                                bytes.extend_from_slice(&(field.len() as u32).to_le_bytes());
                                bytes.extend_from_slice(field.as_bytes());
                            }
                            service(&bytes, out)?;
                            assert_eq!(out.get(6..), Some([invalid].as_slice()), "{op}");
                            PROBES.set(PROBES.get() + 1);
                        }
                    }
                    service(req, out)
                })
            },
        };
        let (_, _, mut page) = start_link(
            "<script>document.documentElement.getAttribute('navigation-probe')</script>",
            Some(link),
            grant,
        );
        assert_eq!(page.errors(), 0);
        assert_eq!(page.history().map(|h| h.revision), grant.then_some(0));
        assert!(page.take_navigation().is_none());
        super::isolate::release(link.key);
    }
    assert_eq!(PROBES.get(), 8);
}

#[test]
fn location_uses_the_judged_base_after_a_policy_refusal() {
    let (_, mut page) = under(
        "base-uri 'self'; script-src 'unsafe-inline'",
        "<base href='https://elsewhere.test/a/'><script>
            history.pushState(null,'','/else/next');
            location.assign('x');
        </script>",
    );
    assert_eq!(page.errors(), 0);
    assert_eq!(
        page.take_navigation().unwrap().url.as_str(),
        "https://app.test/a/x"
    );
}

#[test]
fn script_entries_copy_state_and_traverse_without_a_fetch() {
    let (mut site, mut store, mut s) = start(
        r##"<p id=x></p><script>
    const loc=location;
    if(loc.hash!=="#old%20id" || history.length!==1 || history.state!==null) throw 1;
    const data={x:1};data.self=data;
    history.replaceState(data,"","./first?q#1");
    data.x=2;
    if(history.state.x!==1 || history.state===data || history.state.self!==history.state)throw 2;
    history.state.x=3;
    history.pushState({y:2},"","/second/#2");
    if(history.length!==2 || loc.pathname!=="/second/" || loc!==document.location ||
       loc.href!==document.URL || document.baseURI!==loc.href || document.documentURI!==String(loc))throw 3;
    let log="";
    window.onpopstate=e=>{
        if(!e.isTrusted || e.state!==history.state)throw 4;
        log+=e.state?.x??e.state?.y??"-";
    };
    window.onhashchange=e=>{
        if(!e.isTrusted || e.newURL!==location.href || e.oldURL===e.newURL)throw 5;
        log+="h";document.getElementById("x").textContent=log;
    };
    history.back();
    if(history.state.y!==2)throw 6;
    </script>"##,
    );
    assert_eq!(s.errors(), 0);
    let h = s.history().unwrap();
    assert_eq!(
        (h.entry, h.pushes, h.revision, h.back, h.forward),
        (1, 1, 2, 1, 0)
    );
    assert_eq!(s.next_timer_ms(), Some(0));
    assert!(s.run_due_timer(&mut store, &mut site).unwrap());
    assert_eq!(s.history().unwrap().url, "https://app.test/a/first?q#1");
    assert!(s.traverse(&mut store, &mut site, 1).unwrap());
    assert!(!s.traverse(&mut store, &mut site, 1).unwrap());
    assert!(s.fragment(&mut store, &mut site, "three four").unwrap());
    assert!(s.history().unwrap().fragment_entry);
    assert_eq!(
        s.history().unwrap().url,
        "https://app.test/second/#three%20four"
    );
    assert!(!s.fragment(&mut store, &mut site, "three four").unwrap());
    assert_eq!(s.errors(), 0);
    let snapshot = s.snapshot(&Budget::new(2 << 20).unwrap()).unwrap();
    assert_eq!(first(&snapshot, by_id(&snapshot, "x")), "1h2hh");
}

#[test]
fn entries_are_bounded_same_origin_and_replace_forward_history() {
    let (mut site, mut store, mut s) = start(
        r##"<script>
    for(const url of ["https://app.test.bad/", "https://app.test:81/","http://app.test/","data:,a","https://x@app.test/"]){
        try{history.pushState({},"",url);throw 1}catch(e){if(e.name!=="SecurityError")throw e}
    }
    try{history.pushState(document,"","/x");throw 1}catch(e){if(e.name!=="DataCloneError")throw e}
    if(history.length!==1)throw 1;
    for(let i=0;i<70;i++) history.pushState(i,"","?n="+i);
    history.go(-2);
    window.onpopstate=e=>{
        if(e.state!==67 || history.length!==64)throw 2;
        history.pushState(undefined,"","/new");
        if(history.length!==63 || history.state!==undefined)throw 3;
        location.hash="next";
    };
    </script>"##,
    );
    assert_eq!(s.errors(), 0);
    assert!(s.run_due_timer(&mut store, &mut site).unwrap());
    assert_eq!(s.history().unwrap().url, "https://app.test/new");
    assert!(s.run_due_timer(&mut store, &mut site).unwrap());
    let h = s.history().unwrap();
    assert_eq!(
        (h.url, h.back, h.forward),
        ("https://app.test/new#next", 63, 0)
    );
    assert_eq!(s.errors(), 0);
    site.cancelled = true;
    assert_eq!(
        s.traverse(&mut store, &mut site, -1),
        Err(Termination::Cancelled)
    );
    assert_eq!(
        s.traverse(&mut store, &mut Site::default(), -1),
        Err(Termination::Cancelled)
    );
}

#[test]
fn pending_limit_counts_only_actual_requests() {
    let (mut site, mut store, mut page) = start(
        r##"<script>
    for(let i=0;i<64;i++)history.back();
    history.go(0);history.go();history.go(NaN);location.hash="☀".repeat(22000);
    try{history.go(-1);throw 0}catch(e){if(!(e instanceof RangeError))throw e}
    onpopstate=()=>{throw 1};
    </script>"##,
    );
    assert_eq!(page.errors(), 0);
    for _ in 0..64 {
        assert!(page.run_due_timer(&mut store, &mut site).unwrap());
    }
    assert!(!page.run_due_timer(&mut store, &mut site).unwrap());
    assert_eq!(page.errors(), 0);
    assert_eq!(page.history().unwrap().revision, 0);
    store.close_tab(3);
    assert!(page.fragment(&mut store, &mut site, "test").is_err());
    assert!(page.history().is_none());
}

#[test]
fn history_addresses_keep_module_identity_and_require_a_grant() {
    let (mut site, mut store, mut page) = start(
        r##"<base href="../assets/"><script>
        const old=document.URL;
        history.replaceState({},"");
        history.replaceState({},"",null);
        history.pushState({},"","");
        if(document.URL!==old || document.baseURI!=="https://app.test/assets/")throw 1;
        for(const f of [()=>new History(),()=>history.pushState(1),
             ()=>history.replaceState.call({},"",""),()=>history.go.call({},2)]){
            try{f();throw 2}catch(e){if(!(e instanceof TypeError))throw e}
        }
        if("prototype" in Object.getOwnPropertyDescriptor(location,"hash").set)throw 3;
        try{history.pushState(2,"","x".repeat(65537));throw 4}catch(e){if(e.name!=="SecurityError")throw e}
        history.pushState(3,"","x#id");
    </script><script type=module>
        if(import.meta.url!=="https://app.test/a/home" || location.href!=="https://app.test/assets/x#id")throw 5;
    </script>"##,
    );
    assert_eq!(page.errors(), 0);
    assert_eq!(page.history().unwrap().url, "https://app.test/assets/x#id");
    store.close_tab(3);
    assert!(page.traverse(&mut store, &mut site, -1).is_err());
    assert!(page.history().is_none());
    let mut clock = Clock::default();
    let mut plain=load("<script>if('history' in window || 'History' in window || 'onhashchange' in window || 'onpopstate' in window)throw 1;</script>",&mut clock).unwrap().unwrap();
    assert_eq!(plain.errors(), 0);
    assert!(plain.history().is_none());
    assert!(!plain.traverse(&mut clock, 1).unwrap());
    assert!(!plain.fragment(&mut clock, "test").unwrap());
}

fn under(policy: &str, markup: &str) -> (Site, Session) {
    let mut site = Site::default();
    let b = Budget::new(32 << 20).unwrap();
    let mut read = crate::script::Policy::new(&b).unwrap();
    assert!(read.header(policy));
    let page = Session::prepare_with_policy(
        markup,
        &b,
        &mut site,
        true,
        "https://app.test/a/home",
        Some(&read),
        |_, _| false,
    )
    .unwrap()
    .unwrap();
    let options = EngineOptions {
        print: false,
        hash_key: [17, 20],
        verify: true,
        stress: false,
    };
    let page = page.start(options, &mut site).unwrap();
    (site, page)
}

#[test]
fn a_fragment_does_not_cost_a_page_its_base() {
    let (_, mut page) = under(
        "base-uri 'self'; script-src 'unsafe-inline'",
        "<base href=/second/><p id=x>.</p><script>
            document.getElementById('x').firstChild.data=location.hash+' '+document.baseURI
        </script>",
    );
    let published = page.snapshot(&Budget::new(8 << 20).unwrap()).unwrap();
    let seen = first(&published, by_id(&published, "x"));
    assert_eq!(seen, "#old%20id https://app.test/second/");
    assert_eq!(
        page.base().unwrap().unwrap().text(),
        "https://app.test/second/"
    );
}

/// The address that a base is joined to and judged at is the page's when
/// the element came to count, in the page or by script.
#[test]
fn a_move_leaves_the_base_until_the_element_changes() {
    for (policy, first, then) in [
        ("img-src *", "/a/sub/", "/ok/new/"),
        ("base-uri https://app.test/ok/", "/a/home", "/ok/new/"),
        ("base-uri https://app.test/a/", "/a/sub/", "/ok/page"),
    ] {
        let (mut site, mut page) = under(
            &format!("{policy}; script-src 'unsafe-inline'"),
            "<base href=sub/><base href=new/><script>
                const steps=[()=>history.pushState({},'','/ok/page'),
                    ()=>document.querySelector('base').remove(),
                    ()=>history.replaceState({},'','/other/')];
                const go=()=>{if(steps.length){steps.shift()();setTimeout(go,0)}};
                setTimeout(go,0)</script>",
        );
        let base = |page: &Session| page.base().unwrap().unwrap().path_and_query().to_owned();
        let publish = |page: &mut Session| {
            page.snapshot(&Budget::new(8 << 20).unwrap()).unwrap();
        };
        publish(&mut page);
        assert_eq!(base(&page), first, "{policy}");
        for (edited, now) in [(false, first), (true, then), (false, then)] {
            page.run_due_timer(&mut site).unwrap();
            let at = (page.errors(), page.history().unwrap().url.to_owned());
            let said = format!("{policy} {at:?}");
            assert_eq!(
                (page.dirty(), base(&page)),
                (edited, now.to_owned()),
                "{said}"
            );
            publish(&mut page);
        }
        assert!(page.traverse(&mut site, -1).unwrap());
        assert_eq!(base(&page), then, "{policy}");
    }
}

/// The base belongs to the address the page has when its element comes
/// to be the first, however it does; a script can write no `href`.
#[test]
fn a_base_that_comes_to_count_again_is_judged_again() {
    const ANY: &str = "img-src *";
    const OLD: &str = "base-uri https://app.test/a/";
    const NEW: &str = "base-uri https://app.test/ok/";
    let kept = [
        (ANY, "/a/sub/"),
        (OLD, "/a/sub/"),
        (NEW, "/a/home#old%20id"),
    ];
    let again = [(ANY, "/ok/sub/"), (OLD, "/ok/page"), (NEW, "/ok/sub/")];
    let other = [(ANY, "/ok/other/"), (OLD, "/ok/page"), (NEW, "/ok/other/")];
    for (change, all) in [
        ("", kept),
        ("b.remove()", kept),
        ("h.append(b)", kept),
        ("try{a.setAttribute('href','sub/')}catch{}", kept),
        ("try{a.removeAttribute('href')}catch{}", kept),
        (
            "try{h.insertAdjacentHTML('afterbegin','<base href=x/>')}catch{}",
            kept,
        ),
        ("a.remove();h.prepend(a)", again),
        ("h.prepend(a)", again),
        ("h.insertBefore(a,h.firstChild)", again),
        ("h.replaceChildren(a)", again),
        ("h.append(a,b)", again),
        ("h.remove();document.documentElement.prepend(h)", again),
        ("document.documentElement.prepend(h)", again),
        ("h.prepend(b);b.remove()", again),
        ("h.prepend(b);h.append(b)", again),
        ("a.remove()", other),
        ("h.prepend(b)", other),
        ("h.append(b,a)", other),
    ] {
        for (policy, at) in all {
            let (_, mut page) = under(
                &format!("{policy}; script-src 'unsafe-inline'"),
                &format!(
                    "<head><base id=a href=sub/><base id=b href=other/><body><p id=x>.</p>
                    <script>const [a,b]=['a','b'].map(id=>document.getElementById(id));
                        const h=document.head;
                        history.pushState({{}},'','/ok/page');{change};
                        document.getElementById('x').firstChild.data=document.baseURI</script>"
                ),
            );
            let said = format!("{policy} {change}");
            assert_eq!(page.errors(), 0, "{said}");
            let published = page.snapshot(&Budget::new(8 << 20).unwrap()).unwrap();
            let at = format!("https://app.test{at}");
            assert_eq!(first(&published, by_id(&published, "x")), at, "{said}");
            let base = page.base().unwrap().unwrap();
            assert_eq!(base.text(), crate::history::without_hash(&at), "{said}");
        }
    }
}

/// Without a base the address is the base, its fragment too, and a base
/// refused or no address leaves it the same.
#[test]
fn an_address_that_is_the_base_keeps_its_fragment() {
    for base in ["", "<base href=//cdn.test/>", "<base href=javascript:x>"] {
        let (_, mut page) = under(
            "base-uri 'self'; script-src 'unsafe-inline'",
            &format!(
                "{base}<p id=x>.</p><script>document.getElementById('x').firstChild.data=
                    document.baseURI+' '+(document.baseURI===location.href)</script>"
            ),
        );
        let published = page.snapshot(&Budget::new(8 << 20).unwrap()).unwrap();
        let seen = first(&published, by_id(&published, "x"));
        assert_eq!(seen, "https://app.test/a/home#old%20id true", "{base}");
    }
}

/// The spellings that one reader took for another site's address and
/// another for a path of the page's own.
#[test]
fn a_base_is_handed_on_as_the_address_judged() {
    let own = "https://app.test/a/";
    for (href, base) in [
        (
            "\u{a0}https://cdn.test/d/",
            Some("%C2%A0https://cdn.test/d/"),
        ),
        (
            "\u{3000}https://cdn.test/d/",
            Some("%E3%80%80https://cdn.test/d/"),
        ),
        ("ht\ttps://cdn\n.test/d/", None),
        ("//cdn.test/d/", None),
        (" \n d/\t", Some("d/")),
    ] {
        let markup = format!(
            "<base href='{href}'><p id=x>.</p><script>
                document.getElementById('x').firstChild.data=document.baseURI</script>"
        );
        let (_, mut page) = under("base-uri 'self'; script-src 'unsafe-inline'", &markup);
        // Refused, the page's own address is the base, with its fragment
        // where it is read as a text.
        let fragment = if base.is_none() { "#old%20id" } else { "" };
        let base = format!("{own}{}", base.unwrap_or("home"));
        assert_eq!(page.base().unwrap().unwrap().text(), base, "{href:?}");
        let published = page.snapshot(&Budget::new(8 << 20).unwrap()).unwrap();
        let seen = first(&published, by_id(&published, "x"));
        assert_eq!(seen, format!("{base}{fragment}"), "{href:?}");
    }
}

#[test]
fn a_base_is_judged_as_the_host_resolves_it() {
    for (href, admitted) in [
        ("/second/#top", true),
        ("/a b/", true),
        ("https://cdn.test/#top", false),
        (&"a".repeat(6000), true),
        (&"a".repeat(65537), false),
    ] {
        let markup = format!("<base href='{href}'><script>1</script>");
        let (_, page) = under("base-uri 'self'; script-src 'unsafe-inline'", &markup);
        let own = page.base().unwrap().unwrap().text() == "https://app.test/a/home";
        assert_eq!(own, !admitted, "{href}");
    }
}
