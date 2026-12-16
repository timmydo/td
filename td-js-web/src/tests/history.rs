use super::*;
#[derive(Default)]
struct Site(bool);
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
        self.0
    }
}
impl PageHost for Site {
    fn has_history(&self) -> bool {
        true
    }
    fn initial_fragment(&self) -> Option<&str> {
        Some("old id")
    }
}

fn start(src: &str) -> (Site, Storage, StoredSession) {
    let mut site = Site::default();
    let b = Budget::new(32 << 20).unwrap();
    let mut store = Storage::new(&b).unwrap();
    let queue = Session::prepare_scripts(src, &b, &mut site, false, "https://app.test/a/home")
        .unwrap()
        .unwrap();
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
    site.0 = true;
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
    history.go(0);history.go();history.go(NaN);location.hash="☀".repeat(700);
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
        try{history.pushState(2,"","x".repeat(4096));throw 4}catch(e){if(e.name!=="SecurityError")throw e}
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
