//! Dedicated workers opt in to a bounded catalog and run in slices.
use super::*;

const URL: &str = "https://a.example/site/doc";
fn options() -> EngineOptions {
    EngineOptions {
        hash_key: [1, 2],
        verify: true,
        stress: false,
        print: false,
    }
}
fn script(source: &str) -> WorkerScript<'_> {
    WorkerScript {
        url: "https://a.example/site/work.js",
        source,
    }
}
fn prepare(body: &str, catalog: &[WorkerScript<'_>]) -> Prepared {
    let mut page = Session::prepare_scripts(
        body,
        &Budget::new(48 << 20).unwrap(),
        &mut Clock::default(),
        false,
        URL,
    )
    .unwrap()
    .unwrap();
    assert!(page.enable_workers(catalog).unwrap());
    page
}
fn session(body: &str, source: &str) -> Session {
    let s = prepare(body, &[script(source)])
        .start(options(), &mut Clock::default())
        .unwrap();
    assert_eq!(s.errors(), 0);
    s
}
fn drain(s: &mut Session) -> usize {
    let mut turns = 0;
    let mut h = Clock::default();
    while s.worker_pending() {
        assert!(s.run_worker_slice(&mut h).unwrap());
        turns += 1;
        assert!(turns < 200);
    }
    assert!(!s.run_worker_slice(&mut h).unwrap());
    assert_eq!(s.errors(), 0);
    turns
}
fn result(s: &mut Session, expected: &str) {
    let doc = s.snapshot(&Budget::new(2 << 20).unwrap()).unwrap();
    assert_eq!(first(&doc, by_id(&doc, "out")), expected);
}

#[test]
fn isolated_graph_messages_and_microtasks() {
    let mut s = session(
        r#"<p id=out>start</p><script>
        const out=document.getElementById('out');
        const w=new Worker('work.js');
        const child={x:10}, o={a:child,b:child};
        o.loop=o;
        o.values=[,undefined,-0,7n,NaN,Infinity,'\ud800'];
        Object.defineProperty(o,'__proto__',{value:child,enumerable:true});
        w.onmessage=e=>{
            if(e.target!==w || !e.isTrusted) throw 1;
            const r=e.data;
            if(typeof r==='string') { out.textContent+=r; return; }
            if(r.loop!==r || r.a!==r.b || r.a!==r.__proto__ || r.a.x!==11 ||
                0 in r.values || !(1 in r.values) || 1/r.values[2]!==-Infinity ||
                r.values[3]!==7n || !Number.isNaN(r.values[4]) ||
                r.values[5]!==Infinity || r.values[6]!=='\ud800') throw 2;
            out.textContent+=':'+child.x;
        };
        JSON.parse=JSON.stringify=Map.prototype.get=()=>{throw 1};
        Array.prototype.toJSON=Object.prototype.toJSON=()=>{throw 2};
        w.postMessage(o);
        child.x=20;
        Promise.resolve().then(()=>w.postMessage('done'));
    </script>"#,
        r#"
        if(typeof document!=='undefined'||typeof fetch!=='undefined'||typeof localStorage!=='undefined'||
           typeof Worker!=='undefined'||typeof importScripts!=='undefined'||typeof print!=='undefined') throw 1;
        let blocked=false;
        try { Function('return 5')(); } catch { blocked=true; }
        if(!blocked) throw 2;
        JSON.parse=JSON.stringify=Map.prototype.get=()=>{throw 1};
        Object.prototype.toJSON=()=>{throw 2};
        self.onmessage=e=>{
            if(e.data==='done') {postMessage(':done');close();throw 1;}
            e.data.a.x++;
            postMessage(e.data);
            Promise.resolve().then(()=>postMessage(':job'));
        };
    "#,
    );
    assert!(drain(&mut s) >= 6);
    result(&mut s, "start:20:job:done");
}

#[test]
fn round_robin_progress_termination_and_stop() {
    let mut h = Clock::default();
    let mut s = prepare(
        r#"<p id=out>go</p><script>
        const out=document.getElementById('out');
        const busy=new Worker('busy.js'), fast=new Worker('work.js');
        busy.postMessage('late');
        busy.onmessage=()=>{throw 1};
        fast.onmessage=e=>{out.textContent+=e.data;busy.terminate();busy.terminate()};
        setTimeout(()=>{out.textContent+=':timer'},0);
    </script>"#,
        &[
            script("Promise.resolve().then(()=>postMessage(':reply'));"),
            WorkerScript {
                url: "https://a.example/site/busy.js",
                source: "while(true){}",
            },
        ],
    )
    .start(options(), &mut h)
    .unwrap();
    assert!(s.run_worker_slice(&mut h).unwrap());
    assert!(s.run_due_timer(&mut h).unwrap());
    assert_eq!(drain(&mut s), 3);
    result(&mut s, "go:timer:reply");

    let mut s = session("<script>new Worker('work.js')</script>", "while(true){}");
    assert!(s.run_worker_slice(&mut h).unwrap());
    h.stop = true;
    assert_eq!(s.run_worker_slice(&mut h), Err(Termination::Cancelled));
    assert!(!s.worker_pending());
    assert!(s.snapshot(&Budget::new(2 << 20).unwrap()).is_err());
}

#[test]
fn catalog_policy_and_constructor_checks() {
    let b = Budget::new(32 << 20).unwrap();
    let mut h = Clock::default();
    let basic = "<script>if(typeof Worker!=='undefined')throw 1</script>";
    let mut p = Session::prepare_scripts(basic, &b, &mut h, false, URL)
        .unwrap()
        .unwrap();
    assert!(!p.enable_workers(&[]).unwrap());
    assert!(!p
        .enable_workers(
            &[const {
                WorkerScript {
                    url: "https://a.example/a",
                    source: "",
                }
            }; 9]
        )
        .unwrap());
    assert!(!p.enable_workers(&[script(""), script("")]).unwrap());
    assert!(!p
        .enable_workers(&[script(&"x".repeat((512 << 10) + 1))])
        .unwrap());
    for mut denied in [
        Session::prepare_scripts(basic, &b, &mut h, false, "http://a.example/")
            .unwrap()
            .unwrap(),
        Session::prepare_classics(basic, &b, &mut h, false)
            .unwrap()
            .unwrap(),
    ] {
        assert!(!denied.enable_workers(&[script("")]).unwrap());
    }
    let mut enabled = prepare("<script>new Worker('work.js')</script>", &[script("")]);
    assert!(!enabled.enable_workers(&[script("throw 1")]).unwrap());
    let mut session1 = enabled.start(options(), &mut h).unwrap();
    assert_eq!(drain(&mut session1), 1);
    for url in [
        "https://b.example/a",
        "https://a.example/a#hash",
        "http://a.example/a",
    ] {
        assert!(!p
            .enable_workers(&[WorkerScript { url, source: "" }])
            .unwrap());
    }
    let s = p.start(options(), &mut h).unwrap();
    assert_eq!(s.errors(), 0);
    let policy = crate::script::Policy::new(&b).unwrap();
    let meta = r#"<meta http-equiv=Content-Security-Policy content="script-src 'unsafe-inline'">
                <script>1</script>"#;
    for (markup, header) in [(basic, Some(&policy)), (meta, None)] {
        let mut p =
            Session::prepare_with_policy(markup, &b, &mut h, false, URL, header, |_, _| false)
                .unwrap()
                .unwrap();
        assert!(!p.enable_workers(&[script("")]).unwrap());
    }
    let mut s = session(
        r#"<base href="https://b.example/site/"><p id=out>?</p><script>
        let count=0;
        try{new Worker('work.js','module');throw 1}catch(e){if(!(e instanceof TypeError))throw e}
        for(const url of ['work.js','https://a.example/site/missing.js','data:,x']) {
            try{new Worker(url)}catch(e){if(e.name==='SecurityError')count++}
        }
        try {new Worker('https://a.example/site/work.js',{type:'module'})}catch(e){if(e instanceof TypeError)count++}
        const w=new Worker('https://a.example/site/work.js');
        w.onerror=()=>document.getElementById('out').textContent=count;
    </script>"#,
        "throw 7",
    );
    drain(&mut s);
    result(&mut s, "4");
}

#[test]
fn transfers_preserve_worker_views_and_aliases() {
    let mut s = session(
        r#"<p id=out>?</p><script>
        const w=new Worker('work.js'), b=new ArrayBuffer(16), v=new Uint16Array(b,4,2);
        w.onmessage=e=>{
            const x=e.data;
            if(x==="detached"){document.getElementById('out').textContent+=":detached";return}
            if(x.v.buffer===x.d.buffer && x.d.buffer===x.b && x.d.byteOffset===3 &&
               x.v.length===2 && x.v.byteOffset===4 && x.v[1]===332 && x.v===x.alias)
                document.getElementById('out').textContent='done';
        };
        w.postMessage({v,b,d:new DataView(b,3,9),get late(){v[1]=331;return v}},{transfer:[b]});
        if(!b.detached)throw 1;
        </script>"#,
        r#"
        onmessage=e=>{
            const x=e.data;
            if(x.late!==x.v || x.v.buffer!==x.b || x.d.buffer!==x.b)throw 2;
            x.v[1]++;x.alias=x.v;
            postMessage(x,[x.b]);
            if(x.b.detached)postMessage("detached");
        };
    "#,
    );
    drain(&mut s);
    result(&mut s, "done:detached");
}

#[test]
fn transfer_admission_and_large_worker_payload() {
    let mut s = session(
        r#"<p id=out>?</p><script>
        const idle=new Worker('work.js'), w=new Worker('work.js');
        const b=new ArrayBuffer(2);
        idle.terminate();
        idle.postMessage(b,[b]);
        if(b.detached)throw 1;
        w.onmessage=e=>{
            if(e.data.length===256000 && e.data[255999]===65)
                document.getElementById('out').textContent='done';
        };
        </script>"#,
        r#"
        const v=new Uint8Array(256000);
        v.fill(65);
        postMessage(v,[v.buffer]);
    "#,
    );
    let mut h = Clock::default();
    for _ in 0..4096 {
        if !s.run_worker_slice(&mut h).unwrap() {
            break;
        }
    }
    assert!(!s.worker_pending());
    assert_eq!(s.errors(), 0);
    result(&mut s, "done");
}

#[test]
fn stored_session_and_limits() {
    let p = prepare(
        r#"<p id=out>?</p><script>
        localStorage.test='ready';
        const w=new Worker('work.js');
        let count=0;
        for(const x of [document,()=>1,new Date(),new Proxy({},{})]) {
            try{w.postMessage(x)}catch(e){if(e.name==='DataCloneError')count++}
        }
        try{w.postMessage(1,[{}])}catch(e){if(e.name==='DataCloneError')count++}
        for(let i=0;i<32;i++) w.postMessage(i);
        const full=new ArrayBuffer(8);
        try{w.postMessage(42,[full])}catch(e){if(e instanceof RangeError&&!full.detached)count++}
        for(let i=0;i<3;i++) new Worker('work.js').terminate();
        try{new Worker('work.js')}catch(e){if(e instanceof RangeError)count++}
        w.addEventListener('message',e=>{
            document.getElementById('out').textContent=localStorage.test+count+':'+e.data;
        });
    </script>"#,
        &[script(
            "onmessage=e=>{postMessage(typeof localStorage+e.data);close()}",
        )],
    );
    let mut store = Storage::new(&Budget::new(8 << 20).unwrap()).unwrap();
    let mut h = Clock::default();
    let mut s = store
        .start("https://a.example", 4, p, options(), &mut h)
        .unwrap()
        .unwrap();
    assert_eq!(s.errors(), 0);
    for _ in 0..16 {
        if !s.worker_pending() {
            break;
        }
        assert!(s.run_worker_slice(&mut store, &mut h).unwrap());
    }
    assert!(!s.worker_pending());
    assert_eq!(s.errors(), 0);
    let doc = s.snapshot(&Budget::new(2 << 20).unwrap()).unwrap();
    assert_eq!(first(&doc, by_id(&doc, "out")), "ready7:undefined0");
}

#[test]
fn queue_quota_and_worker_memory_failure_are_local() {
    let mut s = session(
        r#"<p id=out>?</p><script>
        const w=new Worker('work.js');
        let ok=0;
        try{w.postMessage('x'.repeat(262144))}catch(e){if(e instanceof RangeError)ok++}
        try{w.postMessage('x'.repeat(262145))}catch(e){if(e.name==='DataCloneError')ok++}
        try{w.postMessage(Array(4096).fill('a'))}catch(e){if(e.name==='DataCloneError')ok++}
        const chunk='x'.repeat(220000);
        for(let i=0;i<4;i++)w.postMessage(chunk);
        try{w.postMessage(chunk)}catch(e){if(e instanceof RangeError)ok++}
        w.onmessage=e=>{if(e.data==='before')ok++};
        w.onerror=e=>document.getElementById('out').textContent='local'+ok;
    </script>"#,
        "postMessage('before'); new ArrayBuffer(10*1024*1024);",
    );
    drain(&mut s);
    result(&mut s, "local5");
}

#[test]
fn wire_rejects_at_the_first_unsupported_value() {
    let mut s = session(
        r#"<p id=out>?</p><script>
        const w=new Worker('work.js');
        const out=document.getElementById('out');
        const reject=x=>{try{w.postMessage(x);throw 0}catch(e){if(e.name!=='DataCloneError')throw e}};
        reject({x:new Date(),get y(){throw 1}});
        reject(Object.setPrototypeOf(document.createElement('i'),Object.prototype));
        const b=new ArrayBuffer(16), v=new DataView(b);
        reject({get a(){b.transfer();return 0},get b(){return v}});
        reject(new ArrayBuffer(25*1024*1024));
        w.onmessage=e=>out.textContent=e.data;
    </script>"#,
        r#"
        const send=postMessage;
        delete self.postMessage;
        delete self.close;
        try{send(self);throw 1}catch(e){if(e.name!=='DataCloneError')throw e}
        try{send('x'.repeat(262144))}catch(e){
            if(e instanceof RangeError)send("ok")
        }
    "#,
    );
    drain(&mut s);
    result(&mut s, "ok");
}

#[test]
fn shared_address_limit_script_grant_distinguishes_refusal_from_memory() {
    let b = Budget::new(1024).unwrap();
    let valid = format!("https://a.example/{}", "x".repeat(6000));
    let granted = |url| {
        crate::workers::Pool::grant(&b, URL, &[WorkerScript { url, source: "" }])
            .map(|pool| pool.is_some())
    };
    assert_eq!(granted("https://invalid host/"), Ok(false));
    assert_eq!(granted(&valid), Err(Termination::OutOfMemory));
}

#[test]
fn shared_address_limit_for_worker_scripts() {
    let url = format!("https://a.example/{}", "w".repeat(6000));
    let body = format!("<script>new Worker('{url}')</script>");
    let page = prepare(
        &body,
        &[WorkerScript {
            url: &url,
            source: "",
        }],
    );
    let session = page.start(options(), &mut Clock::default()).unwrap();
    assert_eq!(session.errors(), 0);
}

#[test]
fn source_grants_are_single_use_and_bound_to_a_session() {
    fn setup() -> Session {
        let mut h = Clock::default();
        let body = r#"<p id=out>waiting</p><script>
            const w=new Worker('work.js');
            w.onmessage=e=>document.getElementById('out').textContent=e.data;
            w.onerror=()=>document.getElementById('out').textContent='error';
            w.postMessage('ok');
            setTimeout(()=>w.terminate(),0);
        </script>"#;
        let mut p = Session::prepare_async_scripts(
            body,
            &Budget::new(32 << 20).unwrap(),
            &mut h,
            true,
            URL,
        )
        .unwrap()
        .unwrap();
        assert!(!p.enable_worker_requests().unwrap());
        p.enable_dynamic_import(1);
        assert!(p.enable_worker_requests().unwrap());
        p.start(options(), &mut h).unwrap()
    }
    let mut s = setup();
    let mut other = setup();
    let request = s.take_worker().unwrap();
    assert_eq!(request.url(), "https://a.example/site/work.js");
    assert!(!request.cancelled());
    assert!(s.take_worker().is_none());
    assert!(!s.worker_pending());
    assert!(!other.deliver_worker(&request, Some("throw 1")).unwrap());
    assert!(s
        .deliver_worker(&request, Some("onmessage=e=>postMessage(e.data)"))
        .unwrap());
    assert!(request.cancelled());
    assert!(!s.deliver_worker(&request, None).unwrap());
    drain(&mut s);
    result(&mut s, "ok");
    let pending = other.take_worker().unwrap();
    assert!(other.run_due_timer(&mut Clock::default()).unwrap());
    assert!(pending.cancelled());
    assert!(!other.deliver_worker(&pending, None).unwrap());
    let mut stale = setup();
    let pending = stale.take_worker().unwrap();
    drop(stale);
    assert!(pending.cancelled());
    let mut refused = setup();
    let pending = refused.take_worker().unwrap();
    assert!(refused
        .deliver_worker(&pending, Some(&"x".repeat(MAX_WORKER_SOURCE + 1)))
        .unwrap());
    drain(&mut refused);
    result(&mut refused, "error");
}

#[test]
fn intl_formats_worker_chart_labels_without_network_access() {
    let mut page = session(
        r#"<p id=out>start</p><script>
        const worker=new Worker("work.js");
        worker.onmessage=e=>document.querySelector("p").textContent=e.data;
        </script>"#,
        r#"postMessage(new Intl.DateTimeFormat("en").format(0)+" "+new Intl.NumberFormat().format(1205)
            +" "+new Intl.DateTimeFormat("es-ES").format(Date.UTC(2026,11,27)))"#,
    );
    drain(&mut page);
    result(&mut page, "1/1/1970 1,205 27/12/2026");
}

#[test]
fn worker_text_codecs_do_not_require_network_or_document_grants() {
    let mut page = session(
        r#"<p id=out>start</p><script>
        const w=new Worker("work.js");
        w.onmessage=e=>document.querySelector("p").textContent=e.data;
    </script>"#,
        r#"
        const u=new TextEncoder().encode("a😀");
        const d=new TextDecoder("utf8",{fatal:true});
        postMessage(d.decode(u.subarray(0,2),{stream:true})+d.decode(u.subarray(2)));
    "#,
    );
    drain(&mut page);
    result(&mut page, "a😀");
}

#[test]
fn dom_exception_in_worker_uses_its_own_intrinsic() {
    let mut s = session(
        r#"<p id=out>start</p><script>
        const w=new Worker("work.js");
        w.onmessage=e=>document.querySelector("p").textContent=e.data;
    </script>"#,
        r#"
        const D=DOMException;
        globalThis.DOMException=null;
        try{postMessage(()=>{})}catch(e){if(e instanceof D&&e.code===25)postMessage(e.name)}
    "#,
    );
    drain(&mut s);
    result(&mut s, "DataCloneError");
}
