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
fn long_browser_address_in_fetch_and_xhr() {
    let mut s = session(
        r#"<script>
        const url="https://app.test/"+"a".repeat(65536-17);
        fetch(new Request(url));
        const x=new XMLHttpRequest();
        x.open("GET",url);x.send();
        try{new Request(url+"a");throw 1}catch(e){if(!(e instanceof TypeError))throw e}
        </script>"#,
    );
    assert_eq!(s.errors(), 0);
    for _ in 0..2 {
        assert_eq!(s.take_fetch().unwrap().reference.len(), 65536);
    }
    assert!(s.take_fetch().is_none());
}

#[test]
fn form_data_dispatch_creates_a_fresh_event_despite_constructor_changes() {
    let mut s = session(
        r#"<p id=x>pending</p><form></form><script>
        const x=document.querySelector('p'), form=document.querySelector('form');
        const unrelated=new Event('test');
        let substituted=false, received=0;
        form.addEventListener('test',()=>{substituted=true});
        form.addEventListener('formdata',e=>{
            if(e instanceof FormDataEvent && e instanceof Event && e.isTrusted && e.formData instanceof FormData)received++;
        });
        Object.setPrototypeOf(FormDataEvent,function(){return unrelated;});
        try{
            const data=new FormData(form);
            if(substituted || unrelated.isTrusted)throw "unrelated";
            const own=new FormDataEvent('formdata',{formData:data});
            if(own===unrelated || own.isTrusted || own.formData!==data)throw 'constructor';
            form.dispatchEvent(own);
            x.textContent=received+'/'+substituted+'/'+unrelated.isTrusted;
        }catch(e){x.textContent=String(e);}
    </script>"#,
    );
    assert_timer_text(&mut s, "1/false/false");
}

#[test]
fn form_data_image_coordinates_are_only_for_image_inputs() {
    let mut s = session(
        r#"<p id=x>pending</p>
       <form><button type=image name=act value=go>Act</button><input type=submit name=action value=save></form>
       <script>
          const f=document.querySelector('form');
          const b=new FormData(f,f.querySelector('button'));
          const i=new FormData(f,f.querySelector('input'));
          document.querySelector('p').textContent=b.get('act')+'/'+b.has('act.x')+'/'+i.get('action');
       </script>"#,
    );
    assert_timer_text(&mut s, "go/false/");
}

#[test]
fn form_data_event_reentry_and_escaped_entries_never_mutate_the_snapshot() {
    let mut s = session(
        r#"<p id=x>pending</p><form><input name=a value=1></form><script>
        const x=document.querySelector("p"),form=document.querySelector("form");
        try{
            let error, seen;
            form.addEventListener("formdata",e=>{
                if(!(e instanceof FormDataEvent))return;
                seen=e.formData;seen.append("event","ok");
                try{new FormData(form)}catch(e){error=e.name;}
            });
            const f=new FormData(form);
            seen.delete('event');
            const pair=[...f][0];pair[1]="bad";
            x.textContent=error+'/'+f.get('a')+'/'+f.get('event');
        }catch(e){x.textContent=String(e)}
    </script>"#,
    );
    assert_timer_text(&mut s, "InvalidStateError/1/ok");
}

#[test]
fn form_data_never_confuses_a_payload_with_a_delimiter() {
    // The fixture host supplies the same random value on every draw.
    let mut s = session(
        r#"<p id=x>pending</p><script>
        const x=document.querySelector("p");
        try {
            const d=new FormData(), kind=new Response(d).headers.get('content-type');
            d.append('part','\r\n--'+kind.split('boundary=')[1]+'\r\n');
            fetch('/path',{method:"POST",body:d}).catch(e=>x.textContent=e.name);
        } catch(e){x.textContent=String(e)}
    </script>"#,
    );
    assert_timer_text(&mut s, "TypeError");
    assert!(s.take_fetch().is_none());
}

#[test]
fn form_data_orders_edits_and_serializes_the_snapshot() {
    let mut s = session(
        r#"<p id=x>pending</p><script>
        const x=document.querySelector("p");
        try{
            const f=new FormData();
            f.append("key","old");f.append("keep","k");f.append("key","2");
            if(f.get("key")!=="old" || f.getAll("key").join("/")!=="old/2")throw 1;
            f.set("key","a\nb\rc\r\nd");f.delete("keep");f.append('a"\n',"b");
            if(f.get("no")!==null || f.has("keep") || [...f.keys()].join()!=='key,a"\n')throw 2;
            const seen=[]; f.forEach((v,k,obj)=>{if(f!==obj)throw 3;seen.push(k+v);});
            if(seen.length!==2||[...f][0][1]!==f.get("key")||[...f.values()][1]!=="b")throw 4;
            fetch("/api",{method:"POST",body:f});
            f.set("key","late");
            x.textContent="ok";
        }catch(e){x.textContent=String(e)}
    </script>"#,
    );
    assert_timer_text(&mut s, "ok");
    let req = s.take_fetch().unwrap();
    let body = req.body.unwrap();
    let boundary = body
        .content_type()
        .unwrap()
        .strip_prefix("multipart/form-data; boundary=")
        .unwrap();
    assert!((27..=70).contains(&boundary.len()));
    let want=format!("--{boundary}\r\nContent-Disposition: form-data; name=\"key\"\r\n\r\na\r\nb\r\nc\r\nd\r\n--{boundary}\r\nContent-Disposition: form-data; name=\"a%22%0D%0A\"\r\n\r\nb\r\n--{boundary}--\r\n");
    assert_eq!(body.as_bytes(), want.as_bytes());
}

#[test]
fn form_data_uses_only_owned_public_controls_and_an_explicit_submitter() {
    let mut s = session(
        r#"<p id=x>pending</p>
        <input form=f name=early value="a"><form id=f>
        <input name=t value=first><input name=p type=password value=secret>
        <input type=text autocomplete=cc-number name=card value=private>
        <input type=checkbox checked name=yes><input type=checkbox name=no>
        <input disabled name=bad value=no><input name=other form=g>
        <fieldset disabled><legend><input name=legend value=ok></legend><input name=skip></fieldset>
        <input type=file name=pick><button name=submit value=go>Go</button></form>
        <form id=g><button>Other</button></form><input form=f name=t value=second>
        <script>
        const x=document.querySelector('p');
        try{
            const f=document.querySelector('#f'), b=f.querySelector('button');
            f.querySelector('input').value='edited';
            const d=new FormData(f,b);
            f.querySelector('input').value='later';
            if(d.getAll('t').join()!=='edited,second'||d.get('early')!=='a'||d.get('yes')!=='on'||d.get('legend')!=='ok')throw 1;
            const file=d.get("pick");
            if(!(file instanceof File)||file.name!==""||file.size!==0||file.type!=="application/octet-stream")throw 6;
            if(d.get('submit')!=='go'||new FormData(f).has('submit'))throw 2;
            for(const k of ['p','card','bad','no','other','skip'])if(d.has(k))throw 3;
            let denied=0;
            try{new FormData(f,f.querySelector('input'))}catch(e){if(e.name==='TypeError')denied++;}
            try{new FormData(f,document.querySelector('#g button'))}catch(e){if(e.name==='NotFoundError')denied++;}
            if(denied!==2)throw 4;
            const r=new Request('https://example.org/',{method:'POST',body:d});
            if(!r.headers.get('Content-Type').startsWith('multipart/form-data; boundary='))throw 5;
            fetch(r);
            x.textContent="public";
        }catch(e){x.textContent=String(e)}
    </script>"#,
    );
    assert_timer_text(&mut s, "public");
    let req = s.take_fetch().unwrap();
    let body = req.body.unwrap();
    let raw = core::str::from_utf8(body.as_bytes()).unwrap();
    assert!(raw.contains("name=\"t\"\r\n\r\nedited"));
    assert!(raw.contains(
        "name=\"pick\"; filename=\"\"\r\nContent-Type: application/octet-stream\r\n\r\n\r\n--"
    ));
    assert!(!raw.contains("secret") && !raw.contains("private") && !raw.contains("later"));
}

#[test]
fn form_data_xhr_keeps_script_file_bytes_and_escapes_its_name() {
    let mut s = session(
        r#"<p id=x>pending</p><script>
       const n=document.querySelector('p');
       try {
           const x=new XMLHttpRequest(),d=new FormData();
           const file=new File([new Uint8Array([0,255,10,13])],"f",{type:"image/png"});
           d.append("save",file);if(d.get("save")!==file)throw 1;
           d.set("save",file,'x"\nfile');if(d.get("save").name!=='x"\nfile')throw 2;
           d.append("blob",new Blob(["v"]));if(d.get("blob").name!=="blob")throw 3;
           Object.defineProperty(d.get("save"),"name",{get(){throw 4}});
           Object.defineProperty(file,"type",{get(){throw 5}});
           d.entries=()=>{throw 6};
           x.open("POST","/save");x.send(d);d.delete("save");
           n.textContent="sent";
       }catch(e){n.textContent=String(e)}
    </script>"#,
    );
    assert_timer_text(&mut s, "sent");
    let body = s.take_fetch().unwrap().body.unwrap();
    let raw = body.as_bytes();
    let part =
        b"name=\"save\"; filename=\"x%22%0Afile\"\r\nContent-Type: image/png\r\n\r\n\0\xff\n\r\r\n";
    assert!(raw.windows(part.len()).any(|p| p == part));
    let second = b"filename=\"blob\"\r\nContent-Type: application/octet-stream\r\n\r\nv";
    assert!(raw.windows(second.len()).any(|p| p == second));
}

#[test]
fn form_data_checks_the_encoded_upload_including_framing() {
    let mut s = session(
        r#"<p id=x>pending</p><script>
        const n=document.querySelector("p");
        try {
            const d=new FormData(),a=new Uint8Array(1048576);
            d.append("x",new Blob([a]));
            fetch("large",{method:"POST",body:d}).catch(e=>n.textContent=e.name);
        }catch(e){n.textContent=String(e)}
    </script>"#,
    );
    assert_timer_text(&mut s, "TypeError");
    assert!(s.take_fetch().is_none());
}

#[test]
fn headers_blob_uses_the_current_type_without_reviving_a_deleted_label() {
    let mut s = session(
        r#"<p id=x>.</p><script>
       const n=document.getElementById("x");
       const req=new Request("https://example.org/",{method:"POST",body:"data"});
       req.headers.delete("content-type");
       const r=new Response("data");r.headers.set("Content-Type","application/json");
       const c=r.clone(); c.headers.delete("Content-Type");
       Promise.all([r.blob(),c.blob(),req.clone().blob()]).then(([a,b,d])=>{
           n.textContent=a.type+"/"+b.type+"/"+d.type;
       });
       fetch(req);
    </script>"#,
    );
    let sent = s.take_fetch().unwrap();
    assert!(sent.headers.is_empty());
    assert_eq!(sent.body.unwrap().content_type(), None);
    assert_timer_text(&mut s, "application/json//");
}

#[test]
fn headers_combine_sort_and_guard_snapshots() {
    let mut s = session(
        r#"<p id=x>start</p><script>
      const n=document.getElementById("x");
      try {
        const h = new Headers([["X-z","  a\t"],["x-A","first"],["X-Z","b"]]);
        if (h.get('X-Z')!=='a, b' || !h.has('x-a') || h.get('absent')!==null) throw 1;
        const rows=[];
        h.forEach((v,k,self)=>{if(self!==h)throw 2;rows.push(k+'='+v)});
        if(rows.join('|')!=='x-a=first|x-z=a, b')throw 3;
        if([...h.keys()].join()!=='x-a,x-z'||[...h.values()].join()!=='first,a, b'||[...h][1][0]!=='x-z')throw 4;
        h.delete("X-A"); h.set("Cookie","a=1");
        const r=new Request("https://example.org/",{method:"POST",headers:h,body:"data"});
        const c=r.clone();
        h.set("x-z","later"); c.headers.set("X-z","copy");
        for(const key of ['Cookie','Set-Cookie','Host','Origin','Referer','Content-Length','Connection',
           'Sec-Fetch-Site','Proxy-Authorization','Access-Control-Request-Headers','User-Agent']) {
           r.headers.append(key,'bad');
           if(r.headers.has(key))throw 5;
        }
        r.headers.set('X-HTTP-Method-Override','GET, TRACE');
        if(r.headers.has('x-http-method-override') || r.headers.get('x-z')!=='a, b')throw 6;
        if(!r.headers.get('Content-type').startsWith('text/plain'))throw 7;
        const a=new Response("abc",{headers:{"X-A":"v","set-cookie":"no"}});
        const b=a.clone();a.headers.delete("x-a");
        if(b.headers.get('x-A')!=='v'||b.headers.has('set-cookie'))throw 8;
        for(const fail of [()=>new Headers([['x']]),()=>h.get('bad name'),()=>h.set('ok','bad\r\nname'),
          ()=>new Headers({'x':'\0'}),()=>h.delete(''),()=>h.set('x','€')]) {
          let failed=false;try{fail()}catch(e){failed=e instanceof TypeError;}if(!failed)throw 9;
        }
        n.textContent='ready';
      } catch(e) { n.textContent=String(e); }
    </script>"#,
    );
    assert_timer_text(&mut s, "ready");
}

#[test]
fn headers_xhr_validates_before_sending_and_resets_on_open() {
    let mut s = session(
        r#"<p id=x>start</p><script>
      const n=document.getElementById("x"),x=new XMLHttpRequest();
      try {
        const wrong=(f,name)=>{try{f();return false;}catch(e){return e.name===name;}};
        if (!wrong(()=>x.setRequestHeader('X','v'),'InvalidStateError'))throw 1;
        x.open('GET','https://example.org/');
        if(!wrong(()=>x.setRequestHeader('bad key','v'),'SyntaxError'))throw 2;
        if(!wrong(()=>x.setRequestHeader('X','a\r\nb'),'SyntaxError'))throw 3;
        x.setRequestHeader('x-old','no'); x.open('GET','https://example.org/');
        if(x.getResponseHeader('x')!==null||x.getAllResponseHeaders()!=='')throw 4;
        x.setRequestHeader('Cookie','ignored');
        x.setRequestHeader('X-Test',' a ');x.setRequestHeader('x-test','b');x.send();
        if(!wrong(()=>x.setRequestHeader('X','v'),'InvalidStateError'))throw 5;
        n.textContent='sent';
      } catch(e) { n.textContent=String(e); }
    </script>"#,
    );
    assert_timer_text(&mut s, "sent");
    assert_eq!(s.take_fetch().unwrap().headers.as_str(), "x-test:a, b\n");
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
                headers: "",
                url: "https://t.example/data",
                status: 200,
                body: b"\xef\xbb\xbf{\"key\":\"B\"}",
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
        headers: "",
        url: "https://t.example/",
        status,
        body: body.as_bytes(),
        redirected: false,
    }
}

#[test]
fn explicit_queue_and_policy_inputs() {
    fn send<T: Send>() {}
    send::<FetchRequest>();
    let mut h = Clock::default();
    let mut ungranted = super::load(
        "<script>if('fetch' in window || 'Response' in window || 'ReadableStream' in window || 'ReadableStreamDefaultReader' in window) throw 1;</script>",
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
    let text = first.body.as_ref().unwrap();
    assert_eq!(text.as_bytes(), "x\u{fffd}".as_bytes());
    assert_eq!(text.content_type(), Some("text/plain;charset=UTF-8"));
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
                headers: "",
                url: "https://t.example/new",
                status: 200,
                body: b"withheld",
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
fn timeout_signal_is_a_later_private_task_with_one_named_reason() {
    let mut h = Clock::default();
    let mut s = session(
        r#"<p id=x>.</p><script>
        const n=document.getElementById("x");
        const a=AbortSignal.timeout(0);
        if (!(a instanceof AbortSignal) || a.reason!==undefined) throw 1;
        a.throwIfAborted();
        n.textContent+=a.aborted;
        a.onabort=e=>{
            if (!e.isTrusted || e.target!==a || !a.aborted ||
                !(a.reason instanceof DOMException) || a.reason.name!=="TimeoutError") throw 2;
            try {a.throwIfAborted();throw 3} catch(err) {if(err!==a.reason) throw err}
            n.textContent+="!";
            fetch("never",{signal:a}).catch(err=>n.textContent+=err===a.reason);
        };
        clearTimeout(1);
        AbortController.prototype.abort=()=>{throw 4};
        </script>"#,
    );
    assert_timer_text(&mut s, ".false");
    assert!(s.run_due_timer(&mut h).unwrap());
    assert_timer_text(&mut s, ".false!true");
    assert!(s.take_fetch().is_none());
    assert!(!s.run_due_timer(&mut h).unwrap());
    assert_eq!(s.errors(), 0);
}

#[test]
fn timeout_signal_cancels_pending_fetch_once() {
    let mut h = Clock::default();
    let mut s = session(
        r#"<p id=x>.</p><script>
        const n=document.getElementById("x"), signal=AbortSignal.timeout("25.8");
        signal.onabort=()=>n.textContent+="A";
        fetch("pending",{signal}).then(()=>n.textContent+="late",
            e=>n.textContent+=e===signal.reason && e.name==="TimeoutError");
        </script>"#,
    );
    assert_eq!(s.next_timer_ms(), Some(25));
    let req = s.take_fetch().unwrap();
    h.ms = 24;
    assert!(!s.run_due_timer(&mut h).unwrap());
    assert!(!req.ticket.cancelled());
    h.ms = 25;
    assert!(s.run_due_timer(&mut h).unwrap());
    assert!(req.ticket.cancelled());
    assert!(!s
        .deliver_reply(&mut h, &req.ticket, response(200, "late"))
        .unwrap());
    assert!(!s.run_due_timer(&mut h).unwrap());
    assert_timer_text(&mut s, ".Atrue");
    assert_eq!(s.errors(), 0);
}

#[test]
fn timeout_signal_enforces_range_without_timer_wraparound() {
    let mut h = Clock::default();
    let mut s = session(
        r#"<p id=x>.</p><script>
        const n=document.getElementById("x");
        for(const v of [undefined, -1, NaN, Infinity, -Infinity, 9007199254740992, Symbol()]) {
            try {AbortSignal.timeout(v);throw 1}
            catch(e) {if(!(e instanceof TypeError)) throw e}
        }
        const a=AbortSignal.timeout(4294967301);
        a.onabort=()=>n.textContent+="A";
        AbortSignal.timeout(9007199254740991);
        n.textContent+="ok";
        </script>"#,
    );
    assert_timer_text(&mut s, ".ok");
    assert_eq!(s.next_timer_ms(), Some(4_294_967_301));
    h.ms = 4_294_967_300;
    assert!(!s.run_due_timer(&mut h).unwrap());
    h.ms += 1;
    assert!(s.run_due_timer(&mut h).unwrap());
    assert_timer_text(&mut s, ".okA");
    assert_eq!(s.next_timer_ms(), Some(9_007_199_254_740_991));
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
        fetch("bad",{headers:{"bad name":"not sent"}}).catch(denied);
        fetch("x".repeat(65537)).catch(denied);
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
        const input=new Uint8Array(8192);
        for(const body of ['x'.repeat(8192), input, new Blob([input])]){
            fetch("/post",{method:"POST",body})
                .catch(e=>document.getElementById('x').textContent+=e.name);
        }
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
    assert_timer_text(&mut small, ".TypeErrorTypeErrorTypeError");
    let mut s = session(
        r#"<p id=x>.</p><script>
        fetch("/post",{method:"POST",body:"x".repeat(1<<20)})
            .catch(e=>document.getElementById('x').textContent+=e.name);
    </script>"#,
    );
    let req = s.take_fetch().unwrap();
    assert_eq!(req.body.as_ref().unwrap().as_bytes().len(), 1 << 20);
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

#[test]
fn binary_reads_are_independent_and_never_lend_the_reply() {
    let mut s = session(
        r#"<p id=x>.</p><script>
        const n=document.getElementById('x');
        fetch('/bytes').then(async r=>{
            const a=r.clone(), b=r.clone(), c=r.clone(), d=r.clone();
            const buf=await r.arrayBuffer();
            if(!(buf instanceof ArrayBuffer) || !r.bodyUsed || a.bodyUsed) throw 1;
            const expected='239,187,191,0,255,65';
            if(new Uint8Array(buf).join()!==expected) throw 2;
            new Uint8Array(buf).fill(0);
            const bytes=await a.bytes();
            if(!(bytes instanceof Uint8Array) || bytes.join()!==expected) throw 3;
            bytes.fill(42);
            const blob=await b.blob();
            if(!(blob instanceof Blob) || blob.type!=='' || blob.size!==6 ||
               (await blob.bytes()).join()!==expected) throw 4;
            if(await c.text()!=='\0�A' || await blob.text()!=='\0�A') throw 5;
            try{await d.json();throw 6}catch(e){if(!(e instanceof SyntaxError)) throw e}
            for(const resp of [r,a,b,c,d]){
                if(!resp.bodyUsed) throw 7;
                try{await resp.bytes();throw 8}catch(e){if(!(e instanceof TypeError))throw e}
                try{resp.clone();throw 9}catch(e){if(!(e instanceof TypeError))throw e}
            }
            n.textContent='ok';
        }).catch(()=>n.textContent='failed');
        </script>"#,
    );
    let req = s.take_fetch().unwrap();
    assert!(s
        .deliver_reply(
            &mut Clock::default(),
            &req.ticket,
            FetchReply::Response {
                headers: "",
                status: 200,
                url: "https://t.example/bytes",
                redirected: false,
                body: b"\xef\xbb\xbf\x00\xffA"
            }
        )
        .unwrap());
    assert_timer_text(&mut s, "ok");
}

#[test]
fn null_and_zero_length_bodies_have_distinct_consumption_rules() {
    let mut s = session(
        r#"<p id=x>.</p><script>
        const n=document.getElementById('x');
        fetch('/empty').then(async r=>{
            if((await r.blob()).size || (await r.bytes()).length ||
               (await r.arrayBuffer()).byteLength || await r.text()!=='' || r.bodyUsed) throw 1;
            n.textContent+='null';
        });
        fetch('/zero').then(async r=>{
            if((await r.blob()).size!==0 || !r.bodyUsed) throw 2;
            n.textContent+='zero';
        });
        </script>"#,
    );
    for (status, text) in [(204, "ignored"), (200, "")] {
        let req = s.take_fetch().unwrap();
        assert!(s
            .deliver_reply(&mut Clock::default(), &req.ticket, response(status, text))
            .unwrap());
    }
    assert_timer_text(&mut s, ".nullzero");
}

#[test]
fn buffer_and_blob_uploads_snapshot_visible_bytes_and_metadata() {
    let mut s = session(
        r#"<script>
        const bytes=new Uint8Array([0,128,255,65,0]);
        const file=new File([bytes.subarray(1,4)],'name',{type:'Text/PLAIN'});
        const trap=()=>{throw 1};
        Object.defineProperty(file,'type',{get:trap});
        Object.defineProperty(file,'size',{get:trap});
        Blob.prototype.arrayBuffer=WeakMap.prototype.get=Uint8Array.prototype.slice=trap;
        fetch('/a',{method:'POST',body:file});
        const view=new DataView(bytes.buffer,2,2);
        Object.defineProperty(view,'byteLength',{get:trap});
        fetch('/b',{method:'PUT',body:view});
        fetch('/c',{method:'DELETE',body:bytes.subarray(1,2)});
        fetch('/d',{method:'PATCH',body:bytes.buffer});
        bytes.fill(0);
        bytes.buffer.transfer();
        </script>"#,
    );
    for (bytes, mime) in [
        (&[128, 255, 65][..], Some("text/plain")),
        (&[255, 65][..], None),
        (&[128][..], None),
        (&[0, 128, 255, 65, 0][..], None),
    ] {
        let req = s.take_fetch().unwrap();
        let body = req.body.as_ref().unwrap();
        assert_eq!(body.as_bytes(), bytes);
        assert_eq!(body.content_type(), mime);
    }
}

#[test]
fn invalid_binary_bodies_and_combined_reply_bound() {
    let mut s = session(
        r#"<p id=x>.</p><script>
        const n=document.getElementById('x');
        function failed(e){if(e instanceof TypeError)n.textContent+='x'}
        const big=new Uint8Array((1<<20)+1);
        fetch('/a',{method:'POST',body:big}).catch(failed);
        fetch('/b',{method:'POST',body:new Blob([big])}).catch(failed);
        fetch('/c',{method:'POST',body:new ArrayBuffer(0,{maxByteLength:1})}).catch(failed);
        fetch('/d',{method:'HEAD',body:new Blob()}).catch(failed);
        fetch('/e',{method:'POST',body:new Proxy(big,{})}).catch(failed);
        fetch('/f',{method:'POST',body:new Blob([],{type:'a'.repeat(2049)})}).catch(failed);
        fetch('/ok',{method:'POST',body:new Blob([big.subarray(1)])}).catch(failed);
        </script>"#,
    );
    assert_timer_text(&mut s, ".xxxxxx");
    let req = s.take_fetch().unwrap();
    assert_eq!(req.reference.as_str(), "/ok");
    assert_eq!(req.body.as_ref().unwrap().as_bytes().len(), 1 << 20);
    let bytes =
        td_alloc::BudgetVec::filled(&Budget::new(4 << 20).unwrap(), (3 << 20) + 1, 255).unwrap();
    assert!(s
        .deliver_reply(
            &mut Clock::default(),
            &req.ticket,
            FetchReply::Response {
                headers: "",
                status: 200,
                url: "https://t.example/upload",
                redirected: false,
                body: &bytes
            }
        )
        .unwrap());
    assert_timer_text(&mut s, ".xxxxxxx");
}

#[test]
fn validate_binary_body_before_reporting_abort() {
    let mut s = session(
        r#"<p id=x>.</p><script>
        const n=document.getElementById('x'), control=new AbortController();
        control.abort('stopped');
        const big=new Uint8Array((1<<20)+1);
        for(const body of [{}, new Proxy(big,{}), new ArrayBuffer(0,{maxByteLength:1}),
                big, new Blob([big]), big.subarray(1)]) {
            fetch('/x',{method:'POST',body,signal:control.signal})
                .catch(e=>n.textContent+=e instanceof TypeError?'x':e);
        }
        </script>"#,
    );
    assert!(s.take_fetch().is_none());
    assert_timer_text(&mut s, ".xxxxxstopped");
}

#[test]
fn upload_snapshots_follow_argument_getters_and_ignore_detached_bytes() {
    let mut s = session(
        r#"<script>
        const body=new Uint8Array([1,2]);
        fetch('/a',{method:'POST',body,get signal(){body.buffer.transfer()}});
        fetch('/b',{method:'POST',body});
        fetch('/c',{method:'POST',body:body.buffer});
        </script>"#,
    );
    for _ in 0..3 {
        let req = s.take_fetch().unwrap();
        assert!(req.body.unwrap().as_bytes().is_empty());
    }
}

#[test]
fn xhr_is_async_and_uses_the_fetch_ticket_and_event_path() {
    let mut h = Clock::default();
    let mut s = session(
        r#"<p id=x></p><script>
        const n=document.getElementById("x"), req=new XMLHttpRequest();
        if(!(req instanceof EventTarget) || req.readyState!==req.UNSENT)throw 1;
        req.onreadystatechange=e=>{
            if(e.target!==req || !e.isTrusted)throw 2;
            n.textContent+=req.readyState;
        };
        req.onloadstart=()=>n.textContent+="S";
        req.onload=()=>{
            if(req.responseURL!=="https://t.example/" || req.status!==404 ||
               req.response.id!==7 || req.response!==req.response)throw 3;
            n.textContent+="L";
        };
        req.addEventListener("loadend",()=>n.textContent+="E");
        req.open("get","/api");req.responseType="json";req.send();
    </script>"#,
    );
    assert_timer_text(&mut s, "1S");
    let req = s.take_fetch().unwrap();
    assert_eq!(req.reference.as_str(), "/api");
    assert_eq!(req.method, FetchMethod::Get);
    assert!(s
        .deliver_reply(&mut h, &req.ticket, response(404, r#"{"id":7}"#))
        .unwrap());
    assert_eq!(s.errors(), 0);
    assert_timer_text(&mut s, "1S234LE");
}

#[test]
fn xhr_reopen_abort_and_binary_reply_are_isolated() {
    let mut h = Clock::default();
    let mut s = session(
        r#"<p id=x></p><script>
        const n=document.getElementById("x"), x=new XMLHttpRequest();
        x.open("GET","/a");x.send();
        x.open("GET","/b");x.responseType="arraybuffer";
        x.onload=()=>n.textContent+=new Uint8Array(x.response)[1];
        x.onabort=()=>n.textContent+="A";
        x.onloadend=()=>n.textContent+="E";
        x.send();
        setTimeout(()=>x.abort(),0);
    </script>"#,
    );
    let r = s.take_fetch().unwrap();
    assert_eq!(r.reference.as_str(), "/b");
    assert!(s.run_due_timer(&mut h).unwrap());
    assert!(r.ticket.cancelled());
    assert!(!s
        .deliver_reply(&mut h, &r.ticket, response(200, "bad"))
        .unwrap());
    assert_eq!(s.errors(), 0);
    assert_timer_text(&mut s, "AE");
    let mut s = session(
        r#"<p id=x></p><script>
        const n=document.getElementById("x"), x=new XMLHttpRequest();
        x.open("POST","/b");x.responseType="arraybuffer";
        x.onload=()=>n.textContent+=new Uint8Array(x.response)[1];
        x.send(new Uint8Array([1,2]));
    </script>"#,
    );
    let r = s.take_fetch().unwrap();
    assert_eq!(r.method, FetchMethod::Post);
    s.deliver_reply(&mut h, &r.ticket, response(200, "AB"))
        .unwrap();
    assert_eq!(s.errors(), 0);
    assert_timer_text(&mut s, "66");
}

#[test]
fn completed_or_reopened_requests_never_take_a_later_slot() {
    let mut h = Clock::default();
    let mut s = session(
        r#"<p id=x></p><script>
        const n=document.getElementById("x"), x=new XMLHttpRequest();
        x.open("GET","/one");
        x.onreadystatechange=()=>{
            if(x.readyState===2) {x.open("GET","/two");x.send();}
        };
        x.onload=()=>n.textContent+="bad";
        x.onerror=()=>n.textContent+="e";
        x.onloadend=()=>n.textContent+="!";
        x.send();
    </script>"#,
    );
    let first = s.take_fetch().unwrap();
    s.deliver_reply(&mut h, &first.ticket, response(200, "stale"))
        .unwrap();
    let next = s.take_fetch().unwrap();
    assert_eq!(next.reference.as_str(), "/two");
    s.deliver_reply(&mut h, &next.ticket, FetchReply::NetworkError)
        .unwrap();
    assert_eq!(s.errors(), 0);
    assert_timer_text(&mut s, "e!");
}

#[test]
fn fetch_abort_signal_is_a_single_use_event_target() {
    let mut s = session(
        r#"<p id=x></p><script>
        const n=document.getElementById("x"), c=new AbortController(), a=c.signal;
        if(!(a instanceof EventTarget)) throw 1;
        a.addEventListener("abort",e=>{
            if(!a.aborted || a.reason!==7 || e.target!==a || !e.isTrusted)throw 2;
            n.textContent+="A";
        });
        a.onabort=()=>n.textContent+="B";
        fetch("/a",{signal:a}).catch(e=>n.textContent+=e);
        c.abort(7);c.abort(8);
    </script>"#,
    );
    assert!(s.take_fetch().is_none());
    assert_timer_text(&mut s, "AB7");
}

#[test]
fn xhr_refused_tickets_fail_later_and_abort_suppresses_queued_error() {
    let mut h = Clock::default();
    let mut s = session(
        r#"<p id=x></p><script>
        const n=document.getElementById("x");
        for(let i=0;i<4;i++)fetch("/pending");
        const x=new XMLHttpRequest();
        x.onloadstart=()=>n.textContent+="s";
        x.onerror=()=>n.textContent+="e";
        x.onloadend=()=>n.textContent+="!";
        x.open("GET","/overflow");x.send();n.textContent+="q";
        const y=new XMLHttpRequest();
        y.open("POST","/");y.onerror=()=>n.textContent+="bad";
        y.send("x".repeat(1048577));y.abort();
        if(y.readyState!==0 || x.readyState!==1)throw 1;
    </script>"#,
    );
    assert_eq!(s.errors(), 0);
    assert_timer_text(&mut s, "sq");
    assert!(s.run_due_timer(&mut h).unwrap());
    assert_timer_text(&mut s, "sqe!");
    while s.run_due_timer(&mut h).unwrap() {}
    assert_timer_text(&mut s, "sqe!");
    assert_eq!(s.errors(), 0);
}

#[test]
fn xhr_checks_modes_and_preserves_recycled_slots_on_reentrant_abort() {
    let mut h = Clock::default();
    let mut s = session(
        r#"<p id=x></p><script>
        const n=document.getElementById("x"), x=new XMLHttpRequest();
        if(Object.getPrototypeOf(XMLHttpRequest)!==EventTarget ||
            Object.getPrototypeOf(AbortSignal)!==EventTarget) throw 1;
        for(const args of [["GET","/",true,"u"],["patch","/"],["Ā","/"]]){
            try{x.open(...args);throw 2}catch(e){if(!(e instanceof TypeError))throw e}
        }
        function rejected(method,url,async,name){
            try{x.open(method,url,async);throw 2}catch(e){
                if(!(e instanceof DOMException)||e.name!==name)throw e;
            }
        }
        for(const method of ["connECT","TRACE","track"])rejected(method,"/",true,"SecurityError");
        for(const method of ["","bad name","\t","é"])rejected(method,"/",true,"SyntaxError");
        new XMLHttpRequest().open("GET","/".repeat(65536));
        rejected("GET","/".repeat(65537),true,"SyntaxError");
        rejected("GET","/",false,"InvalidAccessError");
        try{x.send();throw 3}catch(e){if(!(e instanceof DOMException)||e.name!=="InvalidStateError")throw e}
        x.open("GET","/first");
        x.onreadystatechange=()=>{
            if(x.readyState===2){
                const y=new XMLHttpRequest();
                y.open("GET","/other");y.responseType="blob";
                y.onload=()=>{
                    y.responseType="ignored";
                    if(!(y.response instanceof Blob))throw 4;
                    try{y.responseText;throw 5}catch(e){if(e.name!=="InvalidStateError")throw e}
                    n.textContent+=y.response.size;
                };
                y.send();x.abort();
            }
        };
        x.onabort=()=>n.textContent+="a";
        x.send("ignored");
    </script>"#,
    );
    let r = s.take_fetch().unwrap();
    assert!(r.body.is_none());
    s.deliver_reply(&mut h, &r.ticket, response(200, "x"))
        .unwrap();
    assert_eq!(s.errors(), 0);
    let next = s.take_fetch().unwrap();
    assert_eq!(next.reference.as_str(), "/other");
    s.deliver_reply(&mut h, &next.ticket, response(200, "data"))
        .unwrap();
    assert_eq!(s.errors(), 0);
    assert_timer_text(&mut s, "a4");
}

fn stream_test(markup: &str, status: u16, bytes: &[u8], want: &str) {
    let mut s = session(markup);
    let request = s.take_fetch().unwrap();
    s.deliver_reply(
        &mut Clock::default(),
        &request.ticket,
        FetchReply::Response {
            headers: "",
            url: "https://api.example/",
            status,
            body: bytes,
            redirected: false,
        },
    )
    .unwrap();
    assert_eq!(s.errors(), 0);
    assert_timer_text(&mut s, want);
}

#[test]
fn response_body_reader_shares_disturbance_but_clones_are_independent() {
    stream_test(
        r#"<p id=x>.</p><script>
    const n=document.getElementById("x");
    fetch("/").then(async r=>{
        const original=r.body, c=r.clone(), b=r.body, reader=b.getReader();
        if(!original.locked || original===b) throw 8;
        if(b!==r.body || !(b instanceof ReadableStream) ||
            !(reader instanceof ReadableStreamDefaultReader) || r.bodyUsed || !b.locked) throw 1;
        for (const op of [()=>b.getReader(),()=>r.clone(),()=>r.bytes(),()=>b.cancel()]){
            try{await op();throw 2}catch(e){if(!(e instanceof TypeError))throw e}
        }
        const first=await reader.read();
        if(first.done || !(first.value instanceof Uint8Array) || first.value.join()!=="0,1,255")throw 3;
        first.value[0]=77;
        await reader.closed;
        if(!(await reader.read()).done || !r.bodyUsed || c.bodyUsed)throw 4;
        reader.releaseLock();
        try {await reader.read(); throw 5} catch(e) {if(!(e instanceof TypeError))throw e}
        if (b.locked || !(await b.getReader().read()).done)throw 6;
        n.textContent+=(await c.bytes()).join();
    }).catch(e=>n.textContent+="error"+e)
    </script>"#,
        200,
        &[0, 1, 255],
        ".0,1,255",
    )
}

#[test]
fn response_body_iteration_is_chunked_and_releases_on_break_or_end() {
    let memory = Budget::new(1 << 20).unwrap();
    let bytes = td_alloc::BudgetVec::filled(&memory, (2 << 16) + 1, 77).unwrap();
    stream_test(
        r#"<p id=x>.</p><script>
    const n=document.getElementById("x");
    fetch("/").then(async r=>{
        const c=r.clone().body, d=r.clone().body, b=r.body;
        const seen=[];
        for await(const chunk of b){
            if(chunk[0]!==77 || chunk[chunk.length-1]!==77) throw 1;
            seen.push(chunk.length);
            chunk[0]=0;
        }
        if(b.locked || !r.bodyUsed)throw 2;
        for await(const part of c) {if(part[0]!==77)throw 3;break}
        if(c.locked || !(await c.getReader().read()).done)throw 4;
        for await(const chunk of d.values({preventCancel:true})){break}
        if(d.locked)throw 5;
        const reader=d.getReader();
        const next=await reader.read();
        if(next.value.length!==65536)throw 6;
        await reader.cancel("stop");
        if(!(await reader.read()).done)throw 7;
        n.textContent+=seen.join();
    }).catch(e=>n.textContent+="error"+e)
    </script>"#,
        200,
        &bytes,
        ".65536,65536,1",
    )
}

#[test]
fn response_body_release_abort_and_cancel_settle_pending_readers() {
    stream_test(
        r#"<p id=x>.</p><script>
    const n=document.getElementById("x"), c=new AbortController();
    fetch("/",{signal:c.signal}).then(async r=>{
        const other=r.clone(), third=r.clone(), b=r.body, a=b.getReader();
        const closed=a.closed;
        a.releaseLock();
        if(a.closed!==closed)throw 6;
        try{await closed;throw 1}catch(e){if(!(e instanceof TypeError))throw e}
        if(b.locked || r.bodyUsed)throw 2;
        await other.body.cancel();
        if(!other.bodyUsed || !(await other.body.getReader().read()).done)throw 3;
        const reader=b.getReader(), done=reader.closed;
        c.abort("aborted");
        for(const result of [done,reader.read(),third.text()]){
            try{await result;throw 4}catch(e){if(e!=="aborted")throw e}
        }
        if(!third.body.locked || !third.bodyUsed)throw 7;
        reader.releaseLock();
        if(reader.closed===done) throw 8;
        try{await reader.closed;throw 9}catch(e){if(!(e instanceof TypeError))throw e}
        n.textContent+="ok";
    }).catch(e=>n.textContent+="error"+e)
    </script>"#,
        200,
        b"data",
        ".ok",
    )
}

#[test]
fn response_body_distinguishes_empty_streams_from_null_bodies() {
    stream_test(
        r#"<p id=x>.</p><script>
    const controller=new AbortController();
    fetch("/",{signal:controller.signal}).then(async r=>{
        const a=r.body.getReader();
        await a.closed;
        controller.abort("late");
        if(r.bodyUsed || !(await a.read()).done || !r.bodyUsed)throw 1;
        await a.cancel();
        a.releaseLock();
        await r.body.getReader().closed;
        document.getElementById("x").textContent+="empty";
    })
    </script>"#,
        200,
        b"",
        ".empty",
    );
    stream_test(
        r#"<p id=x>.</p><script>
    fetch("/").then(async r=>{
        if(r.body!==null || r.clone().body!==null || await r.text()!=="" || r.bodyUsed)throw 1;
        document.getElementById("x").textContent+="null";
    })
    </script>"#,
        204,
        b"ignored",
        ".null",
    );
}

#[test]
fn response_body_uses_private_intrinsics_to_copy_byte_ranges() {
    stream_test(
        r#"<p id=x>.</p><script>
    const n=document.getElementById("x");
    fetch("/").then(async r=>{
        const original=Uint8Array, bad=()=>{throw 1};
        Uint8Array.prototype.set=bad;
        Object.defineProperty(ArrayBuffer.prototype,"byteLength",{get:bad});
        Uint8Array=bad;
        WeakMap.prototype.get=bad;
        const {value}=await r.body.getReader().read();
        if(!(value instanceof original) || value.join()!=="1,2") throw 2;
        n.textContent+="ok";
    }).catch(e=>n.textContent+="error"+e);
    </script>"#,
        200,
        &[1, 2],
        ".ok",
    )
}

#[test]
fn response_body_options_validate_the_receiver_before_observing_properties() {
    stream_test(
        r#"<p id=x>.</p><script>
    fetch("/").then(async r=>{
        const s=r.body, p=ReadableStream.prototype;
        if(Object.getPrototypeOf(s)!==p||s.values!==s[Symbol.asyncIterator])throw 1;
        const bad={get mode(){throw 2},get preventCancel(){throw 2}};
        for(const fn of [s.values,s.getReader]){
            try{fn.call({},bad);throw 3}catch(e){if(!(e instanceof TypeError))throw e}
            try{fn.call(s,1);throw 4}catch(e){if(!(e instanceof TypeError))throw e}
        }
        const getter=Object.getOwnPropertyDescriptor(ReadableStreamDefaultReader.prototype,"closed").get;
        const result=getter.call({});
        try{await result;throw 5}catch(e){if(!(e instanceof TypeError))throw e}
        if(!s.locked)document.getElementById("x").textContent+="ok";
    })
    </script>"#,
        200,
        b"data",
        ".ok",
    )
}

#[test]
fn constructed_request_snapshots_clones_and_transfers_the_upload() {
    let mut s = session(
        r#"<p id=x>.</p><script>
        const n=document.getElementById("x"),c=new AbortController();
        const bytes=new Uint8Array([0,97,98,0]);
        const r=new Request("https://example.org/a",{method:"put",body:bytes.subarray(1,3),credentials:"omit",mode:"same-origin",redirect:"error",signal:c.signal});
        bytes.fill(0);
        const a=r.clone(), b=new Request(a);
        if(!a.bodyUsed || b.bodyUsed || r.bodyUsed || b.url!=="https://example.org/a" || b.method!=="PUT" ||
            b.mode!=="same-origin" || b.redirect!=="error" || b.credentials!=="omit" || b.signal.aborted) throw 1;
        fetch(b).catch(e=>n.textContent+=e);
        if(!b.bodyUsed)throw 2;
        r.text().then(text=>n.textContent+=text);
        fetch(b).catch(e=>n.textContent+=e.name);
        setTimeout(()=>c.abort("!"),0);
    </script>"#,
    );
    let request = s.take_fetch().unwrap();
    assert_eq!(request.method, FetchMethod::Put);
    assert_eq!(request.credentials, FetchCredentials::Omit);
    assert!(request.same_origin_only && request.reject_redirects);
    assert_eq!(request.body.unwrap().as_bytes(), b"ab");
    assert!(s.take_fetch().is_none());
    assert_timer_text(&mut s, ".abTypeError");
    s.run_due_timer(&mut Clock::default()).unwrap();
    assert!(request.ticket.cancelled());
    assert_timer_text(&mut s, ".abTypeError!");
}

#[test]
fn constructed_response_streams_private_bytes_and_checks_status() {
    let mut s = session(
        r#"<p id=x>.</p><script>
        const n=document.getElementById("x");
        const r=new Response("abc",{status:201,statusText:"Created"});
        if(!r.ok || r.status!==201 || r.statusText!=="Created" || r.url!=="" || r.redirected)throw 1;
        const b=r.clone();
        Promise.all([r.text(),b.blob(),new Response().text()]).then(([a,blob,c])=>{
            n.textContent+=a+" "+blob.type+c;
        });
        if(!r.bodyUsed || !b.bodyUsed || new Response().body!==null)throw 2;
        for(const bad of [
            ()=>new Response("x",{status:204}),()=>new Response(null,{status:199}),
            ()=>new Response(null,{statusText:"a\r\nb"}),()=>new Request("bad:"),
            ()=>new Request("https://example.org/",{body:"x"}),
            ()=>new Request("https://example.org/",{method:"POST",body:new Uint8Array(1048577)}),
            ()=>new Request("https://example.org/",{headers:{"bad name":"x"}})
        ]){let threw=false; try{bad()}catch(e){threw=true;}if(!threw)throw 3;}
    </script>"#,
    );
    assert_timer_text(&mut s, ".abc text/plain;charset=utf-8");
}

#[test]
fn request_resolves_against_the_document_and_rechecks_body_ownership() {
    let b = Budget::new(48 << 20).unwrap();
    let mut host = Clock::default();
    let page=Session::prepare_scripts(r#"<p id=x>.</p><script>
        const r=new Request("item",{method:"POST",body:"original"});
        if(r.url!=="https://example.org/news/item")throw 1;
        const s=r.clone();
        const reader=s.body.getReader();
        let bad=false;
        try{s.clone()}catch(e){bad=e instanceof TypeError;}
        if(!bad)throw 2;
        reader.releaseLock();
        fetch(s,{body:"new"});
        if(s.bodyUsed)throw 3;
        fetch(r,{get signal(){ r.text();return null; }}).catch(e=>document.getElementById("x").textContent=e.name);
    </script>"#,&b,&mut host,false,"https://example.org/news/article").unwrap().unwrap();
    let mut session = page
        .start_with_fetch(
            EngineOptions {
                hash_key: [1, 2],
                stress: false,
                verify: false,
                print: false,
            },
            &mut host,
            &b,
        )
        .unwrap();
    assert_eq!(session.errors(), 0);
    let req = session.take_fetch().unwrap();
    assert_eq!(req.reference.as_str(), "https://example.org/news/item");
    assert_eq!(req.body.unwrap().as_bytes(), b"new");
    assert!(session.take_fetch().is_none());
    assert_timer_text(&mut session, "TypeError");
}

#[test]
fn request_option_getters_can_clone_before_transfer() {
    let mut s = session(
        r#"<p id=x>.</p><script>
        const r=new Request("https://example.org/",{method:"POST",body:"data"});
        const a=new Request(r,{get signal(){r.clone();return null;}});
        if(!r.bodyUsed || a.bodyUsed) throw 1;
        fetch(a,{get body(){a.clone();return null;}});
        if(!a.bodyUsed)throw 2;
        const c=new AbortController();
        const local=new Request("https://example.org/",{method:"POST",body:"ok",signal:c.signal});
        c.abort();
        local.text().then(v=>document.getElementById("x").textContent=v);
    </script>"#,
    );
    let req = s.take_fetch().unwrap();
    assert_eq!(req.body.unwrap().as_bytes(), b"data");
    assert_timer_text(&mut s, "ok");
}

#[test]
fn url_search_params_uploads_snapshot_private_pairs_for_fetch_and_xhr() {
    let mut s = session(
        r#"<p id=x>.</p><script>
        const params=new URLSearchParams("a=one+two&a=%C3%BC");
        const req=new Request("https://example.org/path",{method:"POST",body:params});
        params.append("q","+=*");
        params.toString=URLSearchParams.prototype.toString=()=>{throw 1};
        fetch(req);
        fetch("/direct",{method:"PUT",body:params});
        const xhr=new XMLHttpRequest();
        xhr.open("POST","/xhr");xhr.send(params);
        new Response(params).text().then(t=>document.getElementById("x").textContent=t);
        params.delete("a");
    </script>"#,
    );
    for expected in [
        "a=one+two&a=%C3%BC",
        "a=one+two&a=%C3%BC&q=%2B%3D*",
        "a=one+two&a=%C3%BC&q=%2B%3D*",
    ] {
        let req = s.take_fetch().unwrap();
        let body = req.body.unwrap();
        assert_eq!(body.as_bytes(), expected.as_bytes());
        assert_eq!(
            body.content_type(),
            Some("application/x-www-form-urlencoded;charset=UTF-8")
        );
    }
    assert_timer_text(&mut s, "a=one+two&a=%C3%BC&q=%2B%3D*");
}

#[test]
fn form_upload_limit_counts_encoded_bytes_and_empty_params_keep_a_type() {
    let mut s = session(
        r#"<p id=x>.</p><script>
        const p=new URLSearchParams();
        fetch("/empty",{method:"POST",body:p});
        const repeated="+".repeat(60000);
        for(let i=0;i<6;i++) p.append("k",repeated);
        let caught=false;
        try{new Request("https://example.org/encoded",{method:"POST",body:p});}
        catch(e){caught=e instanceof TypeError;}
        if(!caught)throw 1;
        for(let i=6;i<300;i++) p.append("k",repeated);
        fetch("/large",{method:"POST",body:p}).catch(e=>{
            if(e instanceof TypeError)document.getElementById("x").textContent="denied";
        });
    </script>"#,
    );
    let req = s.take_fetch().unwrap();
    let body = req.body.unwrap();
    assert!(body.as_bytes().is_empty());
    assert_eq!(
        body.content_type(),
        Some("application/x-www-form-urlencoded;charset=UTF-8")
    );
    assert!(s.take_fetch().is_none());
    assert_timer_text(&mut s, "denied");
}
