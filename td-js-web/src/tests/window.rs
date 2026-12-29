use super::*;

#[test]
fn focusing_a_link_pays_for_finding_its_destination() {
    let [short, wide] = [0, 240].map(|count| {
        let attrs = (0..count).map(|i| format!(" a{i}")).collect::<String>();
        let mut p = page(&format!("<a id=b{attrs} href=/>link</a>"), false);
        run(&mut p, "const b=document.getElementById('b')");
        let mut host = Clock::default();
        let mut slices = 1;
        let mut out = p
            .run_script(&mut host, b"for(let i=0;i<200;i++)b.focus()", 2000)
            .unwrap();
        while out == Outcome::Suspended {
            out = p.resume(&mut host, 2000).unwrap();
            slices += 1;
        }
        assert_eq!(out, Outcome::Normal);
        slices
    });
    assert!(wide > short + 10, "short {short}, wide {wide}");
}

#[test]
fn window_requests_keep_the_published_view_during_script() {
    let mut p = page("<input id=q><button id=b></button>", false);
    run(
        &mut p,
        r#"
        const q=document.getElementById("q"),b=document.getElementById("b");
        if(document.activeElement!==document.body || window.scrollX!==0 || pageYOffset!==0)throw 1;
        if(q.focus({preventScroll:true})!==undefined||document.activeElement!==document.body)throw 2;
        q.blur();
        if(scroll!==scrollTo||scrollTo({top:3})!==undefined)throw 3;
        scrollBy(-1,2);b.scrollIntoView(false);
        if(window.scrollY!==0||pageXOffset!==0)throw 4;
        for(const action of [()=>q.click.call({}),()=>q.focus.call({}),()=>q.blur.call({}),
          ()=>q.scrollIntoView.call({}),()=>scrollTo.call(q,1,2),
          ()=>Object.getOwnPropertyDescriptor(Document.prototype,"activeElement").get.call({})]){
            let bad=false;
            try{action()}catch(e){bad=e instanceof TypeError}
            if(!bad)throw 5;
        }
        document.body.remove();
        if(document.activeElement!==document.documentElement)throw 6;
    "#,
    );
}

#[test]
fn window_synthetic_click_has_no_default_action_or_recursion() {
    let mut p=page("<form><button id=b>send</button><input type=file id=f><input type=checkbox id=c><fieldset disabled><button id=d><i id=i></i></button></fieldset></form>",false);
    run(
        &mut p,
        r#"
        const get=id=>document.getElementById(id), b=get("b"), P=PointerEvent;
        let log="";
        document.onsubmit=()=>{throw 1};
        document.onclick=e=>{
            if(e.isTrusted||!(e instanceof P)||!e.cancelable||!e.bubbles||!e.composed||e.detail!==0||e.buttons!==0)throw 2;
            log+=e.target.id;
            if(e.target===b)b.click();
        };
        Object.setPrototypeOf(P,function(){throw 3});
        window.PointerEvent=null;
        WeakMap.prototype.get=WeakMap.prototype.set=null;
        Object.prototype.disabled=true;
        if(b.click()!==undefined)throw 4;
        get("d").click();get("i").click();get("c").click();get("f").click();
        b.disabled=true;b.click();
        if(log!=="bcf"||get("c").checked||get("f").files.length)throw 5;
    "#,
    );
    assert_eq!(p.listener_errors(), 0);
}

#[test]
fn window_synthetic_dispatch_cannot_consume_real_activation() {
    let mut host = Clock::default();
    let budget = Budget::new(32 << 20).unwrap();
    let mut prepared=Session::prepare_scripts(r#"
        <form id=f><button id=b type=button>real</button><button id=s>synthetic</button></form>
        <p id=x></p><script>
        const get=id=>document.getElementById(id),f=get("f"),b=get("b"),s=get("s"),x=get("x");
        const ask=(fill=0)=>navigator.credentials.get({publicKey:{
            challenge:new Uint8Array(32).fill(fill),rpId:"a.example",timeout:120000,userVerification:"required"}});
        let done=false;
        s.onclick=e=>{
            if(e.isTrusted)throw 1;
            if(done){
                try{f.submit()}catch{x.textContent+="blocked"}
                return;
            }
            ask(1).catch(()=>x.textContent+="!");
            f.requestSubmit(s);
        };
        b.onclick=async e=>{
            s.dispatchEvent(new Event("click"));
            s.click();
            await ask();
            done=true;
            s.click();
        };
        </script>"#,&budget,&mut host,false,"https://a.example/").unwrap().unwrap();
    prepared.isolate(crate::isolate::Link {
        key: 967,
        call: isolate::relay,
    });
    let mut session = prepared
        .start(
            EngineOptions {
                hash_key: [1, 2],
                stress: false,
                verify: false,
                print: false,
            },
            &mut host,
        )
        .unwrap();
    let b = by_id(&session.snapshot(&budget).unwrap(), "b");
    session
        .click_at(&mut host, b, Some(b), UiEvent::default())
        .unwrap();
    assert_eq!(session.take_passkey().map(|p| p.challenge), Some([0; 32]));
    assert_eq!(session.errors(), 0);
    assert!(session.take_submission().is_none());
    assert_timer_text(&mut session, "!!");
    let answer = PasskeyResponse {
        client: b"{}",
        authenticator: b"auth",
        raw_id: b"id",
        user: b"id",
        signature: b"sig",
    };
    assert_eq!(
        session.finish_passkey(&mut host, Some(answer)).unwrap(),
        None
    );
    assert_timer_text(&mut session, "!!blocked");
    assert_eq!(session.errors(), 0);
    drop(session);
    isolate::release(967);
}

#[test]
fn window_snapshot_and_requests_round_trip_with_storage_and_isolation() {
    for isolated in [false, true] {
        let mut host = Clock::default();
        let budget = Budget::new(48 << 20).unwrap();
        let mut storage = Storage::new(&budget).unwrap();
        let mut prep = Session::prepare_scripts(
            r#"
            <button id=b>before</button><input id=q><input type=password id=p>
            <script>
            const el=id=>document.getElementById(id), b=el("b"), q=el("q"), p=el("p");
            b.focus(); q.focus({preventScroll:true}); p.focus();
            window.scrollBy(1,5); scrollTo({top:Infinity});
            b.onclick=()=>{
                if(scrollX!==2.25||pageXOffset!==scrollX||scrollY!==20||pageYOffset!==20)throw 1;
                b.textContent=document.activeElement.id||document.activeElement.tagName;
                document.body.blur();q.blur();p.blur();
                scrollBy({left:-5,top:6.5});
            };
            </script>"#,
            &budget,
            &mut host,
            false,
            "https://a.example/",
        )
        .unwrap()
        .unwrap();
        if isolated {
            prep.isolate(crate::isolate::Link {
                key: 968,
                call: isolate::relay,
            });
        }
        let mut s = storage
            .start(
                "https://a.example",
                1,
                prep,
                EngineOptions {
                    hash_key: [1, 2],
                    stress: false,
                    verify: false,
                    print: false,
                },
                &mut host,
            )
            .unwrap()
            .unwrap();
        let doc = s.snapshot(&budget).unwrap();
        let b = by_id(&doc, "b");
        let q = by_id(&doc, "q");
        let p = by_id(&doc, "p");
        assert_eq!(
            s.take_window_requests(),
            WindowRequests {
                focus: Some(FocusRequest::Focus(q, true)),
                scroll: Some(ScrollRequest::To(None, Some(0.)))
            }
        );
        assert_eq!(s.take_window_requests(), WindowRequests::default());
        for (active, name) in [(q, "q"), (p, "BODY")] {
            host.window = WindowState {
                active: Some(active),
                x: 2.25,
                y: 20.,
            };
            s.click(&mut storage, &mut host, b).unwrap();
            assert_eq!(first(&s.snapshot(&budget).unwrap(), b), name);
            assert_eq!(
                s.take_window_requests(),
                WindowRequests {
                    focus: (active == q).then_some(FocusRequest::Blur(q)),
                    scroll: Some(ScrollRequest::By(-5., 6.5))
                }
            );
        }
        assert_eq!(s.errors(), 0);
        storage.close_tab(1);
        assert_eq!(
            s.click(&mut storage, &mut host, b),
            Err(Termination::Cancelled)
        );
        assert_eq!(s.take_window_requests(), WindowRequests::default());
        drop(s);
        if isolated {
            isolate::release(968);
        }
    }
}

#[test]
fn window_focus_and_scroll_requests_keep_generation_and_reject_detached_targets() {
    let mut p = page("<a href=/ id=b>Hi</a><input id=q>", false);
    let b = by_id(p.document(), "b");
    let q = by_id(p.document(), "q");
    run(
        &mut p,
        r#"
        const b=document.getElementById("b");
        b.focus();b.scrollIntoView({block:"end"});
        const spare=document.createElement("a");spare.href="/other";
        spare.focus();spare.scrollIntoView(true);
        document.body.focus();
        document.getElementById("q").blur();
    "#,
    );
    assert_eq!(
        p.dom.window,
        WindowRequests {
            focus: Some(FocusRequest::Focus(b, false)),
            scroll: Some(ScrollRequest::IntoView(b, false))
        }
    );
    let mut host = Clock {
        window: WindowState {
            active: Some(q),
            ..WindowState::default()
        },
        ..Clock::default()
    };
    let out = p
        .run_script(
            &mut host,
            br#"
        const q=document.getElementById("q");
        if(document.activeElement!==q)throw 1;
        q.remove();q.blur();q.scrollIntoView(true);
        if(document.activeElement!==document.body)throw 2;
        scroll(4,NaN);
    "#,
            100_000,
        )
        .unwrap();
    assert_eq!(finish(&mut p, &mut host, out), Outcome::Normal);
    assert_eq!(
        p.dom.window,
        WindowRequests {
            focus: Some(FocusRequest::Focus(b, false)),
            scroll: Some(ScrollRequest::To(Some(4.), Some(0.)))
        }
    );
}

#[test]
fn window_real_submit_survives_nested_synthetic_requests() {
    let mut host = Clock::default();
    let mut s = load(
        r#"
        <form id=f><button type=button id=b>real</button><button id=r>send</button>
        <button id=s>synthetic</button></form>
        <script>
        const get=id=>document.getElementById(id),f=get("f"),s=get("s"),r=get("r");
        s.onclick=()=>f.requestSubmit(s);
        get("b").onclick=()=>{
            s.click();
            f.requestSubmit(r);
            s.dispatchEvent(new Event("click"));
        };
        </script>"#,
        &mut host,
    )
    .unwrap()
    .unwrap();
    let memory = Budget::new(4 << 20).unwrap();
    let doc = s.snapshot(&memory).unwrap();
    let b = by_id(&doc, "b");
    s.click_at(&mut host, b, Some(b), UiEvent::default())
        .unwrap();
    assert_eq!(
        s.take_submission(),
        Some(FormRequest {
            form: by_id(&doc, "f"),
            button: Some(by_id(&doc, "r")),
            invalid: None
        })
    );
    assert_eq!(s.errors(), 0);
}

#[test]
fn window_disabled_focus_does_not_replace_the_last_public_request() {
    let mut p = page("<input id=q><button id=d disabled>stop</button>", false);
    run(
        &mut p,
        r#"
        const q=document.getElementById("q"),d=document.getElementById("d");
        q.focus();d.focus();
    "#,
    );
    let q = by_id(p.document(), "q");
    assert_eq!(p.dom.window.focus, Some(FocusRequest::Focus(q, false)));
    let mut host = Clock {
        window: WindowState {
            active: Some(q),
            ..WindowState::default()
        },
        ..Clock::default()
    };
    let out = p
        .run_script(
            &mut host,
            br#"
        q.disabled=true;
        if(document.activeElement!==document.body)throw 1;
    "#,
            100_000,
        )
        .unwrap();
    assert_eq!(finish(&mut p, &mut host, out), Outcome::Normal);
}
