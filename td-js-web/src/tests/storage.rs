use super::*;

const A: &str = "https://a.example";

fn open(store: &mut Storage, origin: &str, tab: u64, markup: &str) -> StoredSession {
    store
        .load(
            origin,
            tab,
            markup,
            &Budget::new(32 << 20).unwrap(),
            EngineOptions {
                hash_key: [3, 4],
                stress: false,
                verify: false,
                print: false,
            },
            &mut Clock::default(),
        )
        .unwrap()
        .unwrap()
}

fn storage() -> Storage {
    Storage::new(&Budget::new(16 << 20).unwrap()).unwrap()
}

#[test]
fn methods_and_names() {
    let markup = r#"<script>
        const s = localStorage;
        if (s !== window.localStorage || !(s instanceof Storage) || s === sessionStorage ||
            s.length || s.key(0) !== null || s.getItem('missing') !== null) throw 1;
        s.setItem('\ud800', '\udc00');
        s.setItem(123, null);
        s.setItem('\ud800', '\u0000\udc00');
        if (s.key(0) !== '\ud800' || s.key(-1) !== null ||
            s.getItem('\ud800') !== '\u0000\udc00' || s[123] !== 'null') throw 2;
        s.x = 57;
        if (!('x' in s) || s.getItem('x') !== '57' ||
            Object.keys(s).join(',') !== '\ud800,123,x') throw 3;
        delete s.x;
        s.removeItem(123);
        s.setItem('clear', 'hidden');
        if (s.length !== 2 || s.getItem('clear') !== 'hidden') throw 4;
        s.clear();
        if (s.length || 'x' in s || s.x !== undefined) throw 5;
        for (const f of [()=>new Storage(), ()=>s.key(), ()=>s.getItem(Symbol()),
            ()=>s.setItem('x'), ()=>s.removeItem(), ()=>s.clear.call({})]) {
            try { f(); throw 6; } catch (e) { if (!(e instanceof TypeError)) throw e; }
        }
    </script>"#;
    let session = open(&mut storage(), A, 0, markup);
    assert_eq!(session.errors(), 0);
}

#[test]
fn no_ambient_grant() {
    let session = load(
        r#"<script>
        if ("Storage" in window || "sessionStorage" in window || "localStorage" in window) throw 1;
    </script>"#,
        &mut Clock::default(),
    )
    .unwrap()
    .unwrap();
    assert_eq!(session.errors(), 0);
    for origin in [
        "",
        "null",
        "data:text/plain,data",
        "https://",
        "http://a/b",
        "https://x@y",
        &format!("https://{}", "a".repeat(254)),
    ] {
        assert!(storage()
            .load(
                origin,
                0,
                "<script>throw 1</script>",
                &Budget::new(8 << 20).unwrap(),
                EngineOptions {
                    hash_key: [3, 4],
                    stress: false,
                    verify: false,
                    print: false,
                },
                &mut Clock::default()
            )
            .unwrap()
            .is_none());
    }
}

fn check_page(store: &mut Storage, origin: &str, tab: u64, markup: &str) {
    let page = open(store, origin, tab, markup);
    assert_eq!(page.errors(), 0, "{markup}");
}

#[test]
fn tabs_origins_windows_and_revocation() {
    fn send<T: Send>() {}
    send::<Storage>();
    send::<StoredSession>();
    let mut normal = storage();
    let mut private = storage();
    let mut h = Clock::default();
    const EMPTY: &str = "<script>if(localStorage.length||sessionStorage.length) throw 1</script>";
    const SAME: &str = "<script>if(localStorage.a!=='x'||sessionStorage.a!=='y') throw 2</script>";
    const OTHER: &str = "<script>if(localStorage.a!=='x'||sessionStorage.length) throw 3</script>";
    let mut page = open(
        &mut normal,
        A,
        6,
        r#"<p id=x></p><script>
        localStorage.a='x';
        document.addEventListener("click",()=>sessionStorage.a='y');
        setTimeout(()=>document.getElementById("x").textContent=localStorage.a+sessionStorage.a);
    </script>"#,
    );
    let tree = Budget::new(2 << 20).unwrap();
    let doc = page.snapshot(&tree).unwrap();
    let x = by_id(&doc, "x");
    assert!(!page.click(&mut normal, &mut h, x).unwrap());
    assert_eq!(page.next_timer_ms(), Some(0));
    assert!(page.run_due_timer(&mut normal, &mut h).unwrap());
    assert!(page.dirty());
    assert_eq!(
        first(&page.snapshot_over(&tree, Some(&doc)).unwrap(), x),
        "xy"
    );
    check_page(&mut normal, A, 6, SAME);
    check_page(&mut normal, A, 7, OTHER);
    check_page(&mut normal, "http://a.example", 6, EMPTY);
    check_page(&mut normal, "https://a.example:9000", 6, EMPTY);
    check_page(&mut normal, "https://b.example", 6, EMPTY);
    check_page(&mut private, A, 6, EMPTY);
    check_page(
        &mut private,
        A,
        6,
        "<script>localStorage.a='p';sessionStorage.a='q';</script>",
    );
    check_page(
        &mut private,
        A,
        7,
        "<script>if(localStorage.a!=='p'||sessionStorage.length) throw 1</script>",
    );
    check_page(&mut normal, A, 6, SAME);
    assert_eq!(
        page.click(&mut private, &mut h, x),
        Err(Termination::Cancelled)
    );
    assert!(page.snapshot(&tree).is_err());
    drop(private);
    check_page(&mut storage(), A, 6, EMPTY);
    let mut page = open(
        &mut normal,
        A,
        6,
        "<script>setTimeout(()=>localStorage.a='stale')</script>",
    );
    normal.close_tab(6);
    check_page(&mut normal, A, 6, OTHER);
    assert_eq!(
        page.run_due_timer(&mut normal, &mut h),
        Err(Termination::Cancelled)
    );
    assert_eq!(page.next_timer_ms(), None);
    let mut live = open(
        &mut normal,
        A,
        6,
        "<script>setTimeout(()=>{if(localStorage.a)throw 1;sessionStorage.a='new'})</script>",
    );
    normal.clear();
    check_page(&mut normal, A, 6, EMPTY);
    assert!(live.run_due_timer(&mut normal, &mut h).unwrap());
    assert_eq!(live.errors(), 0);
    check_page(
        &mut normal,
        A,
        6,
        "<script>if(sessionStorage.a!=='new') throw 1</script>",
    );
}

#[test]
fn utf16_quota_is_shared_per_origin() {
    let mut s = storage();
    check_page(
        &mut s,
        A,
        1,
        r#"<script>
        const full='\udc00'.repeat(2621438);
        localStorage['😀']=full;
        try { sessionStorage.a=''; throw 1; }
        catch(e) { if(!(e instanceof DOMException)||e.name!=='QuotaExceededError'||e.code!==22)throw e; }
        try { localStorage['😀']=full+'x'; throw 2; }
        catch(e) { if(e.name!=='QuotaExceededError') throw e; }
        if (sessionStorage.length || localStorage['😀']!==full) throw 3;
        localStorage['😀']='';
        sessionStorage.a=full.slice(1);
    </script>"#,
    );
    check_page(
        &mut s,
        A,
        2,
        r#"<script>
        try { sessionStorage.a=''; throw 1; }
        catch(e) { if(e.name!=='QuotaExceededError') throw e; }
    </script>"#,
    );
    check_page(
        &mut s,
        "https://b.example",
        2,
        "<script>localStorage.a='x'</script>",
    );
    s.close_tab(1);
    check_page(
        &mut s,
        A,
        2,
        "<script>sessionStorage.a='';localStorage.removeItem('😀');sessionStorage.clear()</script>",
    );
}

#[test]
fn storage_budget_refusal_preserves_previous_value() {
    let mut s = Storage::new(&Budget::new(8192).unwrap()).unwrap();
    check_page(
        &mut s,
        A,
        1,
        r#"<script>
        localStorage.a='x';
        try { localStorage.a='z'.repeat(8192); throw 1; }
        catch(e) { if(e.name!=='QuotaExceededError') throw e; }
        if (localStorage.a!=='x') throw 2;
    </script>"#,
    );
}

fn options(stress: bool) -> EngineOptions {
    EngineOptions {
        hash_key: [3, 4],
        stress,
        verify: stress,
        print: false,
    }
}

#[test]
fn storage_descriptors_and_inherited_receivers() {
    let page = storage()
        .load(
            A,
            1,
            r#"<script>
        let s=localStorage, other=Object.create(s);
        other.a='x';
        if(s.length || other.a!=='x') throw 1;
        Reflect.set(s,'b',1,other);
        if(s.length || other.b!==1) throw 2;
        Object.prototype.configurable=false;
        Object.defineProperty(s,'x',{__proto__:null,value:9});
        delete Object.prototype.configurable;
        Object.prototype.value='spoof';
        if(Reflect.defineProperty(s,'y',{__proto__:null,enumerable:true})) throw 3;
        delete Object.prototype.value;
        const d=Object.getOwnPropertyDescriptor(s,'x');
        if (d.value!=='9'||!d.enumerable||!d.configurable||!d.writable||s.length!==1) throw 4;
    </script>"#,
            &Budget::new(32 << 20).unwrap(),
            options(true),
            &mut Clock::default(),
        )
        .unwrap()
        .unwrap();
    assert_eq!(page.errors(), 0);
}

#[test]
fn decline_before_grant_and_release_unused_capacity() {
    let mut empty = Storage::new(&Budget::new(Budget::metadata_bytes()).unwrap()).unwrap();
    for markup in [
        "<body>",
        "<meta http-equiv='Content-Security-Policy'><script>throw 1</script>",
    ] {
        assert!(empty
            .load(
                A,
                1,
                markup,
                &Budget::new(8 << 20).unwrap(),
                options(false),
                &mut Clock::default()
            )
            .unwrap()
            .is_none());
    }
    let b = Budget::new(128 << 10).unwrap();
    let mut s = Storage::new(&b).unwrap();
    check_page(
        &mut s,
        A,
        1,
        r#"<script>
        for(let i=0;i<128;i++)localStorage[i]='';
        for(let i=0;i<127;i++)localStorage.removeItem(i);
        if(localStorage.key(0)!=='127') throw 1;
    </script>"#,
    );
    assert!(b.used() < 4096);
    s.close_tab(1);
    s.clear();
    assert_eq!(b.used(), Budget::metadata_bytes());
}

#[test]
fn termination_is_not_a_quota_error() {
    let mut s = storage();
    let mut h = Clock::default();
    let mut p = open(
        &mut s,
        A,
        1,
        "<script>setTimeout(()=>localStorage.x='x')</script>",
    );
    h.stop = true;
    assert_eq!(p.run_due_timer(&mut s, &mut h), Err(Termination::Cancelled));
    assert!(p.next_timer_ms().is_none());
    h.stop = false;
    let result = s.load(
        A,
        1,
        "<script>try{localStorage.x='x'.repeat(16<<20)}catch{}</script>",
        &Budget::new(8 << 20).unwrap(),
        options(false),
        &mut h,
    );
    assert!(matches!(result, Err(Termination::OutOfMemory)));
    check_page(
        &mut s,
        A,
        1,
        "<script>if(localStorage.length)throw 1</script>",
    );
}

#[test]
fn external_classics_use_the_explicit_storage_grant() {
    let mut store = storage();
    let mut host = Clock::default();
    let mut queue = Session::prepare_classics(
        "<script src='a.js'></script>",
        &Budget::new(32 << 20).unwrap(),
        &mut host,
        true,
    )
    .unwrap()
    .unwrap();
    let (id, _) = queue.next_source().unwrap();
    assert!(queue.supply(id, "sessionStorage.setItem('source','external')"));
    let page = store
        .start(A, 1, queue, options(false), &mut host)
        .unwrap()
        .unwrap();
    assert_eq!(page.errors(), 0);
    check_page(
        &mut store,
        A,
        1,
        "<script>if(sessionStorage.getItem('source')!=='external')throw 1</script>",
    );
}

#[test]
fn combined_grant_is_checked_again_on_fetch_delivery() {
    let mut store = storage();
    let mut h = Clock::default();
    let b = Budget::new(48 << 20).unwrap();
    let page = Session::prepare(
        "<script>fetch('/x').then(()=>sessionStorage.reply='wrong')</script>",
        &b,
        &mut h,
    )
    .unwrap()
    .unwrap();
    let mut s = store
        .start_with_fetch(
            A,
            1,
            page,
            EngineOptions {
                hash_key: [1, 2],
                stress: false,
                verify: false,
                print: false,
            },
            &mut h,
            &b,
        )
        .unwrap()
        .unwrap();
    let request = s.take_fetch().unwrap();
    store.close_tab(1);
    let reopened = open(
        &mut store,
        A,
        1,
        "<script>sessionStorage.reply='new'</script>",
    );
    assert_eq!(reopened.errors(), 0);
    assert!(s
        .deliver_reply(
            &mut store,
            &mut h,
            &request.ticket,
            FetchReply::Response {
                headers: "",
                url: "https://a.example/x",
                status: 200,
                body: b"",
                redirected: false
            }
        )
        .is_err());
    assert!(request.ticket.cancelled());
}

#[test]
fn ui_dispatch_rechecks_the_tab_grant() {
    let mut store = storage();
    let mut host = Clock::default();
    let markup = r#"<i id=q></i><script>
        document.onmousedown=()=>{sessionStorage.down="yes";return false};
        document.onclick=()=>{throw 1};
    </script>"#;
    let mut page = open(&mut store, A, 1, markup);
    let mut other = open(&mut store, A, 1, markup);
    let memory = Budget::new(4 << 20).unwrap();
    let q = by_id(&page.snapshot(&memory).unwrap(), "q");
    let r = by_id(&other.snapshot(&memory).unwrap(), "q");
    let data = UiEvent::default();
    assert!(page.ui_interest().has(UiKind::MouseDown));
    assert!(page
        .ui_event(&mut store, &mut host, q, UiKind::MouseDown, data)
        .unwrap());
    check_page(
        &mut store,
        A,
        1,
        "<script>if(sessionStorage.down!=='yes')throw 1</script>",
    );
    store.close_tab(1);
    assert_eq!(
        page.ui_event(&mut store, &mut host, q, UiKind::MouseDown, data),
        Err(Termination::Cancelled)
    );
    assert_eq!(
        other.click_at(&mut store, &mut host, r, None, data),
        Err(Termination::Cancelled)
    );
}

#[test]
fn public_edits_follow_the_session_grant() {
    let mut store = storage();
    let mut host = Clock::default();
    let mut page = open(
        &mut store,
        A,
        1,
        r#"
        <input id=q value=first>
        <script>
            const q=document.getElementById("q");
            q.addEventListener("keydown",e=>{sessionStorage.log=e.key; e.preventDefault()});
            q.addEventListener("input",e=>sessionStorage.log+=e.data);
            q.addEventListener("change",()=>sessionStorage.log+=q.value);
        </script>"#,
    );
    let doc = page.snapshot(&Budget::new(4 << 20).unwrap()).unwrap();
    let q = by_id(&doc, "q");
    assert_eq!(page.control(q), Some(Control::Text("first")));
    let mut edit = open(&mut store, A, 1, "<input id=q><script>0</script>");
    let mut change = open(&mut store, A, 1, "<input id=q><script>0</script>");
    let e = by_id(&edit.snapshot(&Budget::new(4 << 20).unwrap()).unwrap(), "q");
    let c = by_id(
        &change.snapshot(&Budget::new(4 << 20).unwrap()).unwrap(),
        "q",
    );
    let key = public_key(KeyKind::Down);
    assert!(page.keyboard(&mut store, &mut host, q, key).unwrap());
    assert!(!page
        .input(&mut store, &mut host, q, Control::Text("next"), Some("x"))
        .unwrap());
    assert!(!page.change(&mut store, &mut host, q).unwrap());
    assert_eq!(page.control(q), Some(Control::Text("next")));
    check_page(
        &mut store,
        A,
        1,
        "<script>if(sessionStorage.log!=='Kxnext')throw 1</script>",
    );
    store.close_tab(1);
    assert_eq!(
        page.keyboard(&mut store, &mut host, q, key),
        Err(Termination::Cancelled)
    );
    assert!(page.control(q).is_none());
    assert_eq!(
        edit.input(&mut store, &mut host, e, Control::Text("no"), None),
        Err(Termination::Cancelled)
    );
    assert_eq!(
        change.change(&mut store, &mut host, c),
        Err(Termination::Cancelled)
    );
}

#[test]
fn reset_requires_the_original_tab_grant() {
    let mut store = storage();
    let mut host = Clock::default();
    let mut page = open(
        &mut store,
        A,
        1,
        "<input type=checkbox id=q><script>document.getElementById('q').checked=true</script>",
    );
    let doc = page.snapshot(&Budget::new(4 << 20).unwrap()).unwrap();
    let q = by_id(&doc, "q");
    assert_eq!(page.control(q), Some(Control::Checkbox(true)));
    page.reset_controls(&mut store, &mut host, |_| true)
        .unwrap();
    assert_eq!(page.control(q), Some(Control::Checkbox(false)));
    store.close_tab(1);
    assert_eq!(
        page.reset_controls(&mut store, &mut host, |_| true),
        Err(Termination::Cancelled)
    );
    assert!(page.control(q).is_none());
}

#[test]
fn storage_grant_alone_never_exposes_cookies() {
    let session = open(
        &mut storage(),
        A,
        0,
        "<script>if ('cookie' in document) throw 1;</script>",
    );
    assert_eq!(session.errors(), 0);
}

#[test]
fn cookie_grant_forwards_only_checked_reads_and_writes() {
    use td_js::{Binding, BindingError, Reply};

    #[derive(Default)]
    struct Cookies {
        reads: u32,
        writes: u32,
    }
    impl PageHost for Cookies {}
    impl Host for Cookies {
        fn allow_compile_strings(&self) -> bool {
            false
        }
        fn random_u64(&mut self) -> u64 {
            4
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
            false
        }
        fn binding(&mut self, call: &mut Binding<'_>) -> Result<Reply<'_>, BindingError> {
            assert!(call.text(0)?.same(StrView::Latin1(b"cookie")));
            if call.number(1)? == 0.0 {
                self.reads += 1;
                return Ok(Reply::Text("a=one"));
            }
            assert_eq!(call.number(1)?, 1.0);
            assert!(call.text(2)?.same(StrView::Latin1(b"a=two")));
            self.writes += 1;
            Ok(Reply::Undefined)
        }
    }

    for with_storage in [false, true] {
        let b = Budget::new(48 << 20).unwrap();
        let mut h = Cookies::default();
        let mut prepared = Session::prepare(
            r#"<script>
            const prop=Object.getOwnPropertyDescriptor(Object.getPrototypeOf(document),'cookie');
            let n=0;
            try{prop.get.call({});}catch(e){if(e instanceof TypeError)n++;}
            try{prop.set.call(document.body,'bad');}catch(e){if(e instanceof TypeError)n++;}
            if(n!==2||document.cookie!=='a=one')throw 1;
            const inert=new DOMParser().parseFromString("","text/html");
            inert.cookie="no=write";
            if(inert.cookie!=="")throw 2;
            document.cookie={toString(){return 'a=two';}};
        </script>"#,
            &b,
            &mut h,
        )
        .unwrap()
        .unwrap();
        prepared.enable_document_cookie();
        let options = EngineOptions {
            hash_key: [5, 6],
            stress: false,
            verify: false,
            print: false,
        };
        let errors = if with_storage {
            storage()
                .start(A, 0, prepared, options, &mut h)
                .unwrap()
                .unwrap()
                .errors()
        } else {
            prepared.start(options, &mut h).unwrap().errors()
        };
        assert_eq!((errors, h.reads, h.writes), (0, 1, 1));
    }
}

mod indexed;

#[test]
fn damaged_database_images_never_publish_partial_origins() {
    struct Source(Vec<u8>);
    impl Databases for Source {
        fn read(&self, _: &str, out: &mut td_alloc::BudgetVec<u8>) -> Result<(), Termination> {
            Ok(out.try_extend_from_slice(&self.0)?)
        }
        fn write(&self, _: &str, _: &[u8]) -> bool {
            false
        }
    }
    impl Host for Source {
        fn print(&mut self, _: StrView<'_>) {}
        fn utc_offset_seconds(&self, _: i64) -> i32 {
            0
        }
        fn now(&mut self) -> u64 {
            0
        }
        fn wall_time_ms(&mut self) -> i64 {
            0
        }
        fn deadline(&self) -> Option<u64> {
            None
        }
        fn cancelled(&self) -> bool {
            false
        }
        fn random_u64(&mut self) -> u64 {
            0
        }
        fn allow_compile_strings(&self) -> bool {
            false
        }
    }
    impl PageHost for Source {
        fn databases(&self) -> Option<&dyn Databases> {
            Some(self)
        }
    }
    let mut store = storage();
    let mut host = Source(b"IDB1".to_vec());
    host.0.extend_from_slice(&1u64.to_le_bytes());
    let record = b"\x01\0\0\0\x00\xd8\x01\0\0\0\x41\x00";
    host.0.extend_from_slice(record);
    let len = host.0.len();
    let mut load = |host: &mut Source| {
        store.load(
            A,
            1,
            "<script>1</script>",
            &Budget::new(32 << 20).unwrap(),
            EngineOptions {
                hash_key: [2, 3],
                stress: false,
                verify: false,
                print: false,
            },
            host,
        )
    };
    host.0.extend_from_slice(record);
    assert!(load(&mut host).is_err());
    host.0.truncate(len - 1);
    assert!(load(&mut host).is_err());
    host.0.push(0);
    host.0
        .get_mut(4..12)
        .unwrap()
        .copy_from_slice(&(1u64 << 53).to_le_bytes());
    assert!(load(&mut host).is_err());
    host.0
        .get_mut(4..12)
        .unwrap()
        .copy_from_slice(&123u64.to_le_bytes());
    assert!(load(&mut host).unwrap().is_some());
}
