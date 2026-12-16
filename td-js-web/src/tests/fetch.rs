use super::*;

fn load(markup: &str, h: &mut Clock) -> Result<Option<Session>, Termination> {
    Session::load_with_fetch(
        markup,
        &Budget::new(48 << 20).unwrap(),
        EngineOptions {
            hash_key: [4, 5],
            stress: false,
            verify: false,
            print: false,
        },
        h,
        &Budget::new(8 << 20).unwrap(),
    )
}

#[test]
fn promise_completes_after_delivery() {
    let mut h = Clock::default();
    let mut s = load(
        r#"<p id=x>.</p><script>
        let n=document.getElementById('x');
        fetch('/data').then(async r=>{
            if (!r.ok || r.status!==200 || r.url!=='https://t.example/data' || r.bodyUsed) throw 1;
            const other=r.clone();
            n.textContent+=(await r.json()).key;
            if (!r.bodyUsed || other.bodyUsed) throw 2;
            try { await r.text(); throw 3; } catch(e) { if (!(e instanceof TypeError)) throw e; }
            n.textContent+=await other.text();
            queueMicrotask(()=>n.textContent+='!');
        }).catch(()=>n.textContent+='error');
        n.textContent+='A';
    </script>"#,
        &mut h,
    )
    .unwrap()
    .unwrap();
    assert_eq!(s.errors(), 0);
    assert_timer_text(&mut s, ".A");
    let req = s.take_fetch().unwrap();
    assert_eq!(req.reference.as_str(), "/data");
    assert_eq!(req.method, FetchMethod::Get);
    assert_eq!(req.credentials, FetchCredentials::SameOrigin);
    assert!(s.take_fetch().is_none());
    assert!(s
        .deliver_reply(
            &mut h,
            &req.ticket,
            FetchReply::Response {
                url: "https://t.example/data",
                status: 200,
                body: r#"{"key":"B"}"#,
                redirected: false
            }
        )
        .unwrap());
    assert_timer_text(&mut s, r#".AB{"key":"B"}!"#);
}

fn session(markup: &str) -> Session {
    let s = load(markup, &mut Clock::default()).unwrap().unwrap();
    assert_eq!(s.errors(), 0);
    s
}

fn response(status: u16, body: &str) -> FetchReply<'_> {
    FetchReply::Response {
        url: "https://t.example/",
        status,
        body,
        redirected: false,
    }
}

#[test]
fn explicit_queue_and_policy_inputs() {
    fn send<T: Send>() {}
    send::<FetchRequest>();
    let mut h = Clock::default();
    let mut ungranted = super::load(
        "<script>if('fetch' in window || 'Response' in window) throw 1;</script>",
        &mut h,
    )
    .unwrap()
    .unwrap();
    assert_eq!(ungranted.errors(), 0);
    assert!(ungranted.take_fetch().is_none());
    let mut s = session(
        r#"<p id=x>.</p><script>
        const n=document.getElementById('x');
        fetch('submit',{method:'post',body:'x\udc00',credentials:'omit',mode:'same-origin',redirect:'error'})
            .catch(e=>n.textContent+=e.name);
        fetch('https://other.example/',{credentials:'include'}).catch(e=>n.textContent+=e.name);
    </script>"#,
    );
    let first = s.take_fetch().unwrap();
    let second = s.take_fetch().unwrap();
    assert_eq!(first.reference.as_str(), "submit");
    assert_eq!(first.method, FetchMethod::Post);
    assert_eq!(first.body.as_deref(), Some("x\u{fffd}"));
    assert_eq!(first.credentials, FetchCredentials::Omit);
    assert!(first.same_origin_only && first.reject_redirects);
    assert_eq!(second.credentials, FetchCredentials::SameOrigin);
    assert!(!second.same_origin_only && !second.reject_redirects);
    // A mock policy denial and a filtered redirect both reject.
    assert!(s
        .deliver_reply(&mut h, &second.ticket, FetchReply::NetworkError)
        .unwrap());
    assert!(s
        .deliver_reply(
            &mut h,
            &first.ticket,
            FetchReply::Response {
                url: "https://t.example/new",
                status: 200,
                body: "withheld",
                redirected: true
            }
        )
        .unwrap());
    assert_timer_text(&mut s, ".TypeErrorTypeError");
}

#[test]
fn out_of_order_foreign_and_duplicate_replies() {
    let mut h = Clock::default();
    let markup = r#"<p id=x>.</p><script>
        let n=document.getElementById('x');
        fetch('/a').then(async r=>{n.textContent+=(await r.text())+r.ok; fetch('/next')});
        fetch('/b',{method:'HEAD'}).then(async r=>{n.textContent+=r.status+(await r.text())+r.bodyUsed});
    </script>"#;
    let mut s = session(markup);
    let mut other = session(markup);
    let a = s.take_fetch().unwrap();
    let b = s.take_fetch().unwrap();
    let foreign = other.take_fetch().unwrap();
    assert!(!s
        .deliver_reply(&mut h, &foreign.ticket, response(200, "foreign"))
        .unwrap());
    assert!(!foreign.ticket.cancelled());
    assert!(s
        .deliver_reply(&mut h, &b.ticket, response(204, "ignored"))
        .unwrap());
    assert!(b.ticket.cancelled());
    assert_timer_text(&mut s, ".204false");
    assert!(s
        .deliver_reply(&mut h, &a.ticket, response(404, "missing"))
        .unwrap());
    assert_timer_text(&mut s, ".204falsemissingfalse");
    let next = s.take_fetch().unwrap();
    assert_eq!(next.reference.as_str(), "/next");
    assert!(!s
        .deliver_reply(&mut h, &a.ticket, response(200, "duplicate"))
        .unwrap());
    assert!(!next.ticket.cancelled());
    drop(s);
    assert!(next.ticket.cancelled());
}

#[test]
fn abort_before_and_after_handoff() {
    let mut h = Clock::default();
    let mut s = session(
        r#"<p id=x>.</p><script>
        let n=document.getElementById('x');
        const c=new AbortController();
        c.abort("before");
        fetch("pre",{signal:c.signal}).catch(e=>n.textContent+=e);
        const d=new AbortController();
        fetch("queued",{signal:d.signal}).catch(e=>n.textContent+=e.name);
        d.abort();
        const ctrl=new AbortController(), signal=ctrl.signal;
        fetch("inflight",{signal}).catch(e=>n.textContent+=e);
        fetch("host").catch(e=>n.textContent+=e.name);
        setTimeout(()=>{ctrl.abort("after");ctrl.abort("stale");if(!signal.aborted||signal.reason!=="after")throw 1});
    </script>"#,
    );
    assert_timer_text(&mut s, ".beforeAbortError");
    let live = s.take_fetch().unwrap();
    let host = s.take_fetch().unwrap();
    assert_eq!(live.reference.as_str(), "inflight");
    assert!(s.take_fetch().is_none());
    assert!(!live.ticket.cancelled());
    assert!(s.run_due_timer(&mut h).unwrap());
    assert_eq!(s.errors(), 0);
    assert!(live.ticket.cancelled());
    assert!(!s
        .deliver_reply(&mut h, &live.ticket, response(200, "late"))
        .unwrap());
    assert!(s
        .deliver_reply(&mut h, &host.ticket, FetchReply::Abort)
        .unwrap());
    assert_timer_text(&mut s, ".beforeAbortErrorafterAbortError");
}

#[test]
fn bounds_and_task_termination() {
    let mut h = Clock::default();
    let mut s = session(
        r#"<p id=x>.</p><script>
        const n=document.getElementById('x');
        function denied(e){ if(e instanceof TypeError)n.textContent+='x' }
        fetch("bad",{method:"TRACE"}).catch(denied);
        fetch("bad",{method:"POST",body:"€".repeat(349526)}).catch(denied);
        fetch("bad",{body:'no GET body'}).catch(denied);
        fetch("bad",{headers:{Cookie:"not sent"}}).catch(denied);
        fetch("x".repeat(2049)).catch(denied);
        for(let i=0;i<5;i++)fetch(i).catch(denied);
    </script>"#,
    );
    assert_timer_text(&mut s, ".xxxxxx");
    let a = s.take_fetch().unwrap();
    let b = s.take_fetch().unwrap();
    let c = s.take_fetch().unwrap();
    let d = s.take_fetch().unwrap();
    assert!(s.take_fetch().is_none());
    assert!(s
        .deliver_reply(&mut h, &a.ticket, response(100, "bad status"))
        .unwrap());
    assert_timer_text(&mut s, ".xxxxxxx");
    h.stop = true;
    assert_eq!(
        s.deliver_reply(&mut h, &b.ticket, response(200, "ignored")),
        Err(Termination::Cancelled)
    );
    assert!(b.ticket.cancelled() && c.ticket.cancelled() && d.ticket.cancelled());
    assert!(s.snapshot(&Budget::new(2 << 20).unwrap()).is_err());
}

#[test]
fn budget_refusal_and_combined_body_cap() {
    let mut h = Clock::default();
    let mut small = Session::load_with_fetch(
        r#"<p id=x>.</p><script>
        fetch("/post",{method:"POST",body:"x".repeat(8192)})
            .catch(e=>document.getElementById('x').textContent+=e.name);
    </script>"#,
        &Budget::new(16 << 20).unwrap(),
        EngineOptions {
            hash_key: [1, 2],
            stress: false,
            verify: false,
            print: false,
        },
        &mut h,
        &Budget::new(4096).unwrap(),
    )
    .unwrap()
    .unwrap();
    assert!(small.take_fetch().is_none());
    assert_timer_text(&mut small, ".TypeError");
    let mut s = session(
        r#"<p id=x>.</p><script>
        fetch("/post",{method:"POST",body:"x".repeat(1<<20)})
            .catch(e=>document.getElementById('x').textContent+=e.name);
    </script>"#,
    );
    let req = s.take_fetch().unwrap();
    assert_eq!(req.body.as_deref().unwrap().len(), 1 << 20);
    let body =
        td_alloc::BudgetVec::filled(&Budget::new(4 << 20).unwrap(), (3 << 20) + 1, b'z').unwrap();
    assert!(s
        .deliver_reply(
            &mut h,
            &req.ticket,
            response(200, core::str::from_utf8(&body).unwrap())
        )
        .unwrap());
    assert_timer_text(&mut s, ".TypeError");
}

fn options(stress: bool) -> EngineOptions {
    EngineOptions {
        hash_key: [1, 2],
        stress,
        verify: stress,
        print: false,
    }
}

#[test]
fn oversized_ropes_reject_without_flattening() {
    let mut s = Session::load_with_fetch(
        r#"<p id=x>.</p><script>
        let huge='X'.repeat(64);
        for(let i=0;i<19;i++) huge+=huge;
        function reject(e){if (e instanceof TypeError)document.getElementById('x').textContent+='x'}
        fetch(huge).catch(reject);
        fetch('a',{method:huge}).catch(reject);
        fetch('b',{method:'POST',body:huge}).catch(reject);
    </script>"#,
        &Budget::new(12 << 20).unwrap(),
        options(false),
        &mut Clock::default(),
        &Budget::new(1 << 20).unwrap(),
    )
    .unwrap()
    .unwrap();
    assert!(s.take_fetch().is_none());
    assert_timer_text(&mut s, ".xxx");
}

#[test]
fn invalid_options_and_missing_arguments() {
    let mut s = session(
        r#"<p id=x>.</p><script>
        function reject(e){if(e instanceof TypeError)document.getElementById('x').textContent+='x'}
        fetch().catch(reject);
        fetch('a','POST').catch(reject);
        fetch('b',{method:'patch'}).catch(reject);
        fetch('c',{integrity:'test'}).catch(reject);
        fetch(undefined,{method:'PATCH'});
    </script>"#,
    );
    assert_timer_text(&mut s, ".xxxx");
    let req = s.take_fetch().unwrap();
    assert_eq!(req.reference.as_str(), "undefined");
    assert_eq!(req.method, FetchMethod::Patch);
    assert!(s.take_fetch().is_none());
}

#[test]
fn invalid_json_consumes_the_body_under_gc_stress() {
    let mut h = Clock::default();
    let mut s = Session::load_with_fetch(
        r#"<p id=x>.</p><script>
        const node=document.getElementById('x');
        const c=new AbortController();
        c.signal.throwIfAborted();
        c.abort(42);
        try{c.signal.throwIfAborted();throw 1}catch(e){if(e!==42)throw e}
        const fail=()=>{throw 1};
        Promise=WeakMap.prototype.get=WeakMap.prototype.set=Object.keys=JSON.parse=fail;
        fetch('/test').then(async r=>{
            try{await r.json(); throw 1}catch(e){if(!(e instanceof SyntaxError))throw e}
            if(!r.bodyUsed)throw 2;
            try{r.clone();throw 3}catch(e){if(!(e instanceof TypeError))throw e}
            node.textContent='done';
        });
    </script>"#,
        &Budget::new(32 << 20).unwrap(),
        options(true),
        &mut h,
        &Budget::new(1 << 20).unwrap(),
    )
    .unwrap()
    .unwrap();
    assert_eq!(s.errors(), 0);
    let req = s.take_fetch().unwrap();
    assert!(s
        .deliver_reply(&mut h, &req.ticket, response(200, "["))
        .unwrap());
    assert_timer_text(&mut s, "done");
}
#[test]
fn cancellation_between_fetch_and_edit_retires_ticket() {
    let mut h = Clock::default();
    let mut s = session("<input id=x><script>fetch('/ticket')</script>");
    let req = s.take_fetch().unwrap();
    assert!(!req.ticket.cancelled());
    let id = by_id(&s.snapshot(&Budget::new(2 << 20).unwrap()).unwrap(), "x");
    h.stop = true;
    assert_eq!(
        s.input(&mut h, id, Control::Text("x"), Some("x")),
        Err(Termination::Cancelled)
    );
    assert!(req.ticket.cancelled());
}
