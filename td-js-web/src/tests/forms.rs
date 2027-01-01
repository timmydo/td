use super::*;

#[test]
fn relational_queries_follow_live_controls_without_disclosing_private_state() {
    let mut p = page(
        "<form id=f><button id=b>Go</button><input type=password id=p placeholder=p>
         <input type=password placeholder=p value=secret>
         <input id=card autocomplete=cc-number placeholder=c value=secret>
         <input id=token type=hidden value=secret>
         <input autocomplete=one-time-code placeholder=t><a href=/></a></form>",
        false,
    );
    run(
        &mut p,
        r#"
        const f=document.getElementById('f'), b=document.getElementById('b');
        if(f.matches(':has(button:disabled)'))throw 1;
        b.disabled=true;
        if(document.querySelector('form:has(> button:disabled)')!==f)throw 2;
        b.disabled=false;
        if(f.matches(':has(button:disabled)'))throw 3;
        const hidden=()=>f.matches(':not(:has(:placeholder-shown, :visited, input[value]))') &&
            !f.matches(':has(:visited, :placeholder-shown, input[value])');
        if(!hidden())throw 4;
        document.getElementById('p').value='typed';
        document.getElementById('card').value='typed';
        document.getElementById('token').value='changed';
        if(!hidden())throw 5;
        f.remove();
        if(!hidden() || !f.matches(':scope:not(:has([VALUE^=CH i],[value*=e]))'))throw 6;
        if(!f.matches(':scope:has(> input[type=hidden])'))throw 7;
    "#,
    );
}

#[test]
fn css_controls_query_live_values_without_matching_private_fields() {
    let mut p = page(
        "<fieldset disabled><legend><input id=a required></legend><input id=b required></fieldset>
        <select><optgroup disabled><option id=o>name</option></optgroup></select>
        <input id=q placeholder=q><input type=password id=p placeholder=p>
        <input type=password id=s placeholder=s value=secret>
        <input autocomplete=one-time-code id=t placeholder=t>
        <button id=c required>Go</button><div disabled id=d></div><a href=/></a>",
        false,
    );
    run(
        &mut p,
        r#"
        const get=id=>document.getElementById(id);
        if(!get('a').matches(':enabled:required') || !get('b').matches(':disabled:required'))throw 1;
        if(!get('o').matches(':disabled') || get('d').matches(':enabled,:disabled'))throw 2;
        const c=get('c');
        if(!c.matches(':enabled') || c.matches(':required'))throw 3;
        c.disabled=true;
        if(!c.matches(':disabled') || c.matches(':enabled'))throw 4;
        const q=get('q');
        if(!q.matches(':placeholder-shown'))throw 5;
        q.value='typed';
        if(q.matches(':placeholder-shown'))throw 6;
        if(document.querySelector(':placeholder-shown,:visited'))throw 7;
        if(!c.matches('::placeholder, ::selection, ::-webkit-slider-thumb, button'))throw 8;
    "#,
    );
}

#[test]
fn passkey_registration_requires_a_host_click_and_retires_cancelled_intents() {
    let html = r#"<p id=x>.</p><form id=f><button id=b type=button>Make</button></form><script>
        const f=document.getElementById("f"), x=document.getElementById("x");
        try{f.submit();}catch{x.textContent="blocked";}
        document.getElementById("b").addEventListener("click",async ()=>{
            try{
                const result=await navigator.credentials.create({publicKey:{
                    challenge:new Uint8Array(32),timeout:120000,attestation:"none",
                    rp:{id:location.hostname,name:"td-forge"},
                    user:{id:new Uint8Array(32),name:"Integrator",displayName:"Integrator"},
                    pubKeyCredParams:[{type:"public-key",alg:-7}],
                    authenticatorSelection:{userVerification:"required",residentKey:"required"}
                }});
                x.textContent=btoa(String.fromCharCode(...new Uint8Array(result.response.getAuthenticatorData())));
                f.submit();
            }catch{x.textContent="cancelled";}
        });
    </script>"#;
    let mut clock = Clock::default();
    let budget = Budget::new(32 << 20).unwrap();
    let mut s = Session::prepare_scripts(html, &budget, &mut clock, false, "https://example.org/")
        .unwrap()
        .unwrap()
        .start(
            EngineOptions {
                hash_key: [21, 22],
                stress: false,
                verify: false,
                print: false,
            },
            &mut clock,
        )
        .unwrap();
    let tree = s.snapshot(&budget).unwrap();
    let b = by_id(&tree, "b");
    assert_timer_text(&mut s, "blocked");
    s.click(&mut clock, b).unwrap();
    assert_eq!(s.finish_passkey(&mut clock, None).unwrap(), None);
    assert!(s.take_passkey().is_none());
    assert_timer_text(&mut s, "cancelled");
    s.click(&mut clock, b).unwrap();
    assert_eq!(s.take_passkey().unwrap().handle, Some([0; 32]));
    let reply = PasskeyResponse {
        client: b"{}",
        authenticator: b"abc",
        raw_id: b"id",
        user: &[],
        signature: &[],
    };
    assert_eq!(
        s.finish_passkey(&mut clock, Some(reply)).unwrap(),
        Some(by_id(&tree, "f"))
    );
    assert_timer_text(&mut s, "YWJj");
    assert_eq!(s.errors(), 0);
}

#[test]
fn passkey_intents_bind_the_host_and_submit_only_at_success() {
    let html = r#"<form id=f><input type=hidden id=h><button type=button id=b>Sign</button></form>
    <p id=x>.</p><script>
    const f=document.getElementById("f"), b=document.getElementById("b"), x=document.getElementById("x");
    b.addEventListener("click",async ()=>{
        try{
            b.disabled=true;
            const a=await navigator.credentials.get({publicKey:{
                challenge:new Uint8Array(32),rpId:location.hostname,timeout:120000,userVerification:"required"}});
            document.getElementById("h").value=btoa(String.fromCharCode(...new Uint8Array(a.response.signature)));
            f.submit();
            x.textContent="ok";
        }catch{b.disabled=false;x.textContent="rejected";}
    });
    </script>"#;
    let mut clock = Clock::default();
    for (url, rp, allowed) in [
        ("https://sub.example.org/", "location.hostname", true),
        ("https://sub.example.org/", "'example.org'", false),
        ("http://sub.example.org/", "location.hostname", false),
        ("https://192.0.2.1/", "location.hostname", false),
        ("https://[::1]/", "location.hostname", false),
        ("https://[::ffff:192.0.2.1]/", "location.hostname", false),
    ] {
        let budget = Budget::new(32 << 20).unwrap();
        let mut session = Session::prepare_scripts(
            &html.replace("location.hostname", rp),
            &budget,
            &mut clock,
            false,
            url,
        )
        .unwrap()
        .unwrap()
        .start(
            EngineOptions {
                hash_key: [21, 22],
                stress: false,
                verify: false,
                print: false,
            },
            &mut clock,
        )
        .unwrap();
        let tree = session.snapshot(&budget).unwrap();
        let b = by_id(&tree, "b");
        session
            .click_at(&mut clock, b, Some(b), UiEvent::default())
            .unwrap();
        assert_eq!(
            session.take_passkey(),
            allowed.then_some(PasskeyRequest {
                challenge: [0; 32],
                handle: None
            })
        );
        assert!(session.take_submission().is_none());
        if allowed {
            assert_eq!(session.finish_passkey(&mut clock, None).unwrap(), None);
            assert_timer_text(&mut session, "rejected");
            session
                .click_at(&mut clock, b, Some(b), UiEvent::default())
                .unwrap();
            assert!(session.take_passkey().is_some());
            let reply = PasskeyResponse {
                client: b"{}",
                authenticator: b"auth",
                raw_id: b"key",
                user: b"id",
                signature: b"sig",
            };
            assert_eq!(
                session.finish_passkey(&mut clock, Some(reply)).unwrap(),
                Some(by_id(&tree, "f"))
            );
            assert_timer_text(&mut session, "ok");
            let next = session.snapshot(&budget).unwrap();
            assert_eq!(
                next.node(by_id(&next, "h"))
                    .unwrap()
                    .element()
                    .unwrap()
                    .attribute("value"),
                Some("c2ln")
            );
        } else {
            assert_timer_text(&mut session, "rejected");
        }
        assert_eq!(session.errors(), 0);
    }
}

#[test]
fn chart_controls_can_be_created_in_the_html_namespace() {
    let mut p = page("<main></main>", false);
    run(
        &mut p,
        r#"
        const ns="http://www.w3.org/1999/xhtml";
        const make=tag=>document.createElementNS(ns,tag);
        const field=make("input"), label=make("span");
        if(!(field instanceof HTMLInputElement)||field.namespaceURI!==ns||
           field.tagName!=="INPUT"||!(label instanceof HTMLElement))throw 1;
        field.value="hello";
        label.append("Chart");
        document.querySelector("main").append(label,field);
        if(field.value!=="hello"||document.querySelector("main span")!==label)throw 2;
        customElements.define("x-handle",class extends HTMLElement{constructor(){super();this.made=true}});
        if(!make("x-handle").made||!make("script").async)throw 3;
        for(const bad of ["INPUT","a:input"]){
            try{make(bad);throw 4}catch(e){if(!(e instanceof TypeError))throw e}
        }
        try{make("a b");throw 5}catch(e){if(e.name!=="InvalidCharacterError")throw e}
        try{make("xmlns");throw 6}catch(e){if(e.name!=="NamespaceError")throw e}
    "#,
    );
}

#[test]
fn chart_controls_can_initialize_only_an_untouched_detached_input_as_a_range() {
    let mut h = Clock::default();
    let mut s = load(r#"
        <input id=a><input id=p type=password value=private>
        <script>
            const make=()=>document.createElement("input");
            function refused(f){try{f();throw 1}catch(e){if(!(e instanceof TypeError))throw e}}
            const handle=make();
            handle.id="handle";
            handle.setAttribute("aria-label","End date");
            for(const type of ["password","file","hidden","text","checkbox"]){
                refused(()=>handle.setAttribute("type",type));
            }
            handle.setAttribute("TYPE","RANGE");
            refused(()=>handle.removeAttribute("type"));
            refused(()=>handle.toggleAttribute("type",false));
            refused(()=>handle.setAttribute("type","text"));
            handle.value="123";
            if(handle.value!==""||handle.getAttribute("type")!=="RANGE")throw 2;
            document.body.append(handle);
            handle.onkeydown=e=>{e.preventDefault();throw 3};
            const assigned=make(), connected=make();
            assigned.value="held";
            document.body.append(connected);
            for(const el of [assigned,connected,document.getElementById("a"),document.getElementById("p")]){
                refused(()=>el.setAttribute("type","range"));
            }
            const a=document.getElementById("a");
            a.remove();
            refused(()=>a.setAttribute("type","range"));
            if(assigned.value!=="held"||document.getElementById("p").value!=="")throw 4;
        </script>
    "#,&mut h).unwrap().unwrap();
    assert_eq!(s.errors(), 0);
    let memory = Budget::new(2 << 20).unwrap();
    let doc = s.snapshot(&memory).unwrap();
    let handle = by_id(&doc, "handle");
    assert_eq!(s.control(handle), None);
    assert!(!s
        .keyboard(&mut h, handle, public_key(KeyKind::Down))
        .unwrap());
    assert_eq!(s.errors(), 0);
}

#[test]
fn form_script_can_disable_the_button_and_write_a_private_hidden_response() {
    let mut p = page("<form><input id=h type=HIDDEN value=old><button type=button id=b>Go</button><input id=p type=password value=private><input id=t></form>", false);
    run(
        &mut p,
        r#"
        const h=document.getElementById("h"), b=document.getElementById("b");
        const t=document.getElementById("t"), p=document.getElementById("p");
        b.disabled=true;
        if(!b.disabled || !b.hasAttribute("disabled"))throw 1;
        b.disabled=false;
        t.disabled=true;
        if(b.disabled || !t.disabled)throw 2;
        const observer=new MutationObserver(()=>{});
        observer.observe(h,{attributes:true,attributeOldValue:true});
        if(h.matches('[VALUE^="old"]') || document.querySelector('input[value="private"]'))throw 6;
        h.value="signed";
        const records=observer.takeRecords();
        if(records.length!==1 || records[0].oldValue!==null)throw 3;
        if(h.value!=="" || h.getAttribute("value")!==null)throw 4;
        p.value="attempt";
        let rejected=false;
        try{p.disabled=true;}catch{rejected=true;}
        if(!rejected || p.disabled)throw 5;
    "#,
    );
    let tree = p.snapshot(&Budget::new(4 << 20).unwrap()).unwrap();
    for (id, expected) in [("h", "signed"), ("p", "private")] {
        assert_eq!(
            tree.node(by_id(&tree, id))
                .unwrap()
                .element()
                .unwrap()
                .attribute("value"),
            Some(expected)
        );
    }
}

#[test]
fn disabled_buttons_suppress_clicks_on_their_contents() {
    let mut clock = Clock::default();
    let mut session = load(
        r#"<p id=x>.</p><button type=button id=b><span id=s>go</span></button>
        <fieldset disabled><button id=other>other</button></fieldset>
        <script>const b=document.getElementById("b");document.addEventListener("click",()=>{
        document.getElementById("x").textContent+="!";b.disabled=true;});</script>"#,
        &mut clock,
    )
    .unwrap()
    .unwrap();
    let tree = session.snapshot(&Budget::new(4 << 20).unwrap()).unwrap();
    for id in ["s", "s", "b", "other"] {
        session.click(&mut clock, by_id(&tree, id)).unwrap();
    }
    assert_timer_text(&mut session, ".!");
}

#[test]
fn composed_click_finds_the_light_submit_button() {
    let mut clock = Clock::default();
    let mut page = load(
        r#"<p id=x>.</p><form id=f><button id=b><span id=h></span>
        <a href="/other" id=link>other</a></button></form>
        <script>
        const root=document.getElementById('h').attachShadow({mode:'open'});
        root.innerHTML='<span id=target>send</span><input type=checkbox id=check>';
        document.getElementById('f').onsubmit=e=>{
            document.getElementById('x').textContent='canceled';
            e.preventDefault();
        };
        </script>"#,
        &mut clock,
    )
    .unwrap()
    .unwrap();
    let tree = page.snapshot(&Budget::new(4 << 20).unwrap()).unwrap();
    assert!(!page.click(&mut clock, by_id(&tree, "check")).unwrap());
    let link = by_id(&tree, "link");
    assert!(!page
        .click_at(&mut clock, link, Some(link), UiEvent::default())
        .unwrap());
    assert!(!page
        .click_at(&mut clock, link, None, UiEvent::default())
        .unwrap());
    assert_timer_text(&mut page, ".");
    assert!(page
        .click_at(
            &mut clock,
            link,
            Some(by_id(&tree, "b")),
            UiEvent::default()
        )
        .unwrap());
    assert_timer_text(&mut page, "canceled");
    assert!(page.click(&mut clock, by_id(&tree, "target")).unwrap());
    assert_timer_text(&mut page, "canceled");
    assert_eq!(page.errors(), 0);
}

#[test]
fn unobserved_click_submission_uses_a_fresh_receiver() {
    let mut host = Clock::default();
    let mut s = load(
        r#"<form id=f><button id=b>wait</button></form><script>
        const b=document.getElementById('b');
        const fake=new PointerEvent('pointerdown');
        Object.setPrototypeOf(SubmitEvent,function(){return fake});
        document.getElementById('f').onsubmit=e=>{
            if(!e.isTrusted || !(e instanceof SubmitEvent) || !(e instanceof Event) ||
               e.submitter!==b || fake.isTrusted)throw 1;
            b.textContent="submit";
            return false;
        };
    </script>"#,
        &mut host,
    )
    .unwrap()
    .unwrap();
    let memory = Budget::new(4 << 20).unwrap();
    let b = by_id(&s.snapshot(&memory).unwrap(), "b");
    assert!(!s.ui_interest().has(UiKind::Click));
    assert!(s
        .click_at(&mut host, b, Some(b), UiEvent::default())
        .unwrap());
    assert_eq!(first(&s.snapshot(&memory).unwrap(), b), "submit");
    assert_eq!(s.errors(), 0);
}

#[test]
fn unobserved_submit_skips_click_path_dispatch() {
    // A listener-free activation should skip capture and bubble through
    // the deep button content, while still dispatching submit at the form.
    let [unobserved, observed] = [false, true].map(|listen| {
        let markup = format!(
            "<form id=f><button id=go>{}<i id=hit>send</i></button></form>",
            "<span>".repeat(128)
        );
        let mut p = page(&markup, false);
        run(
            &mut p,
            r#"
            document.getElementById("f").onsubmit=e=>{
                if(e.submitter.id!=="go")throw 1;
                e.preventDefault();
            };
        "#,
        );
        if listen {
            run(&mut p, "document.onclick=()=>{}");
        }
        let mut host = Clock::default();
        let mut slices = 1;
        let mut out = p
            .click(&mut host, by_id(p.document(), "hit"), 1_000)
            .unwrap();
        while out == Outcome::Suspended {
            out = p.resume(&mut host, 1_000).unwrap();
            slices += 1;
        }
        assert_eq!(out, Outcome::Normal);
        assert!(p.default_prevented());
        assert_eq!(p.listener_errors(), 0);
        slices
    });
    assert!(
        observed > unobserved + 5,
        "unobserved {unobserved}, observed {observed}"
    );
}

#[test]
fn a_submit_click_on_a_large_page_reaches_its_handler() {
    let mut clock = Clock::default();
    let mut page = load(
        &format!(
            r#"<p id=x>.</p>{}<form id=f><button id=b>send</button></form>
            <script>document.getElementById("f").onsubmit=e=>{{
                document.getElementById("x").textContent+="!";
                e.preventDefault();
            }};</script>"#,
            "<br>".repeat(20_000)
        ),
        &mut clock,
    )
    .unwrap()
    .unwrap();
    let tree = page.snapshot(&Budget::new(32 << 20).unwrap()).unwrap();
    for _ in 0..2 {
        assert!(page.click(&mut clock, by_id(&tree, "b")).unwrap());
    }
    let tree = page.snapshot(&Budget::new(32 << 20).unwrap()).unwrap();
    assert_eq!(first(&tree, by_id(&tree, "x")), ".!!");
    assert_eq!(page.errors(), 0);
}

#[test]
fn submit_inputs_can_block_submission_with_a_custom_error() {
    let mut p = page("<form><input type=submit id=go></form>", false);
    run(
        &mut p,
        r#"
        const go=document.getElementById('go');
        let sent=false;
        go.form.onsubmit=()=>{sent=true};
        go.setCustomValidity("pending");
        if(go.checkValidity() || go.validity.valid || go.validationMessage!=="pending")throw 1;
        go.form.requestSubmit(go);
        if(sent)throw 2;
        go.setCustomValidity("");
        go.form.requestSubmit(go);
        if(!sent)throw 3;
    "#,
    );
}

#[test]
fn user_edits_validate_lengths_before_a_submit_click() {
    let mut h = Clock::default();
    let mut page = load(
        r#"
        <p id=x>.</p><form id=f><input id=q minlength=" +3!" maxlength=4 value=a>
        <button id=b>submit</button></form>
        <script>
            const q=document.getElementById("q"),f=q.form,x=document.getElementById("x");
            if(!q.validity.valid)throw 1;
            q.oninput=()=>x.textContent+=q.validity.tooShort?"S":q.validity.tooLong?"L":"V";
            q.oninvalid=()=>x.textContent+="I";
            f.onsubmit=e=>{
                if(e.submitter.id==="b")x.textContent+="!";
                q.value="a";
                if(!q.validity.valid)throw 2;
                return false;
            };
        </script>"#,
        &mut h,
    )
    .unwrap()
    .unwrap();
    let tree = page.snapshot(&Budget::new(4 << 20).unwrap()).unwrap();
    let q = by_id(&tree, "q");
    let b = by_id(&tree, "b");
    for (value, invalid) in [("a", true), ("abcde", true), ("😀a", false)] {
        assert!(!page.input(&mut h, q, Control::Text(value), None).unwrap());
        assert!(page.click(&mut h, b).unwrap());
        assert_eq!(
            page.take_submission(),
            invalid.then_some(FormRequest {
                form: by_id(&tree, "f"),
                button: Some(b),
                invalid: Some(q)
            })
        );
    }
    assert_timer_text(&mut page, ".SILIV!");
    assert_eq!(page.errors(), 0);
}

#[test]
fn form_ownership_validation_and_submit_events() {
    let mut p = page(
        r#"<form id=f><input id=q name=term type=search required>
      <fieldset disabled><input id=off required></fieldset>
      <button id=b>send</button></form>
      <input type=checkbox id=c required form=f><button id=bad>bad</button>"#,
        false,
    );
    run(
        &mut p,
        r#"
        const f=document.getElementById('f'), q=document.getElementById('q'),
            c=document.getElementById('c'), b=document.getElementById('b');
        if(!(f instanceof HTMLFormElement) || !(b instanceof HTMLButtonElement)
            || !(f instanceof HTMLElement) || !(b instanceof HTMLElement)
            || q.form!==f || c.form!==f || b.form!==f)throw 1;
        const list=f.elements;
        if(list!==f.elements || f.length!==4 || list.length!==4 || list.namedItem('term')!==q
            || list.q!==q || list[2]!==b || list.item(3)!==c || [...list][0]!==q) throw 2;
        let log='';
        f.addEventListener('invalid',e=>{log+=e.target.id;},true);
        c.oninvalid=()=>{log+='c'};
        const v=q.validity;
        if(!v.valueMissing || v.valid || !q.willValidate || !q.required || f.checkValidity()
            || log!=='qc' || !q.validationMessage || document.getElementById('off').willValidate)throw 3;
        q.value='live';c.checked=true;
        if(v.valueMissing || !v.valid || !f.reportValidity())throw 4;
        q.setCustomValidity('try another');
        if(!v.customError || q.validationMessage!=='try another' || f.reportValidity())throw 5;
        q.setCustomValidity('');
        f.onsubmit=e=>{
            if(e instanceof SubmitEvent && e.target===f && e.submitter===b &&
            e.bubbles && e.cancelable)log+='s';
            f.requestSubmit();
            e.preventDefault();
        };
        f.requestSubmit(b);
        if(log!=='qcqs')throw 6;
        c.remove();
        if(c.form!==null || list.length!==3)throw 8;
        let refused=0;
        const foreign=document.createElementNS('http://www.w3.org/2000/svg','button');
        f.appendChild(foreign);
        if(list.length!==3) throw 10;
        for(const item of [q, document.getElementById('bad'),foreign]){
            try{f.requestSubmit(item)}catch(e){refused++}
        }
        if(refused!==3)throw 7;
        q.remove();
        if(list.length!==2 || q.form!==null)throw 9;
    "#,
    );
    assert!(p.dom.submission.is_none());
}

#[test]
fn file_lists_include_only_synthetic_files_and_never_change_the_host() {
    let mut p = page(
        "<input type=file id=f value=secret><input type=password id=p value=secret><input id=q>",
        false,
    );
    run(
        &mut p,
        r#"
        const f=document.getElementById('f'),p=document.getElementById('p');
        if(f.value!=='' || f.getAttribute('value')!==null || p.value!=='' || p.files!==null ||
            !(f.files instanceof FileList) || f.files.length || f.files.item(0)!==null ||
            f.willValidate || p.willValidate) throw 1;
        const dt=new DataTransfer(),file=new File(['abc'],'one.txt',{type:'text/plain'});
        if(dt.items.add(file).getAsFile()!==file)throw 2;
        f.files=dt.files;dt.items.clear();
        if(dt.files.length || f.files[0]!==file || [...f.files][0]!==file ||
            f.files.item(0).size!==3 || f.value!=='C:\\fakepath\\one.txt')throw 3;
        f.value='';if(f.files.length!==0 || f.value!=='')throw 4;
        let caught=false;
        try{f.files=[file]}catch(e){caught=e instanceof TypeError}
        if(!caught)throw 5;
    "#,
    );
    assert!(!p.dirty());
}
