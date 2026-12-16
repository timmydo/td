use super::*;

#[test]
fn shadow_edits_after_publication_keep_a_live_session_dirty() {
    let mut clock = Clock::default();
    let mut session = load(
        r#"<main id=m></main><script>
        const root=document.getElementById("m").attachShadow({mode:"open"});
        root.innerHTML="<span id=t>first</span>";
        setTimeout(()=>root.firstChild.textContent="second",20);
    </script>"#,
        &mut clock,
    )
    .unwrap()
    .unwrap();
    let memory = Budget::new(4 << 20).unwrap();
    let one = session.snapshot(&memory).unwrap();
    assert!(!session.dirty());
    clock.ms = 20;
    assert!(session.run_due_timer(&mut clock).unwrap());
    assert!(session.dirty());
    let next = session.snapshot_over(&memory, Some(&one)).unwrap();
    assert_eq!(first(&next, by_id(&next, "t")), "second");
}

#[test]
fn shadow_publication_preserves_light_dom_and_composed_clicks() {
    let mut p = page(
        "<main><div id=host><b id=light>Light</b></div></main>",
        false,
    );
    run(
        &mut p,
        r#"
        const host=document.getElementById("host"), light=document.getElementById("light");
        const shadow=host.attachShadow({mode:"open"});
        if(shadow!==host.shadowRoot || shadow.host!==host || !shadow.isConnected ||
           !(shadow instanceof ShadowRoot) || !(shadow instanceof DocumentFragment))throw 1;
        shadow.innerHTML='<button id="btn">Hello</button>';
        const btn=shadow.querySelector("button");
        if(btn!==shadow.firstChild || btn.getRootNode()!==shadow ||
           btn.getRootNode({composed:true})!==document || !btn.isConnected ||
           document.querySelector("button")!==null || host.firstChild!==light ||
           host.contains(btn) || shadow.querySelectorAll("button").length!==1 ||
           shadow.innerHTML!=='<button id="btn">Hello</button>')throw 2;
        let clicks="";
        shadow.addEventListener("click",e=>{if(e.target===btn)clicks+="inside "});
        host.addEventListener("click",e=>{
            if(e.target===host && e.eventPhase===2 && e.composedPath()[0]===btn)clicks+="host ";
        });
        document.addEventListener("click",e=>{if(e.target===host)clicks+="doc"});
        btn.dispatchEvent(new Event("click",{bubbles:true}));
        if(clicks!=="inside ")throw 3;
        clicks="";
    "#,
    );
    let memory = Budget::new(8 << 20).unwrap();
    let snapshot = p.snapshot(&memory).unwrap();
    let host = by_id(&snapshot, "host");
    let btn = by_id(&snapshot, "btn");
    assert_eq!(snapshot.node(host).unwrap().first_child(), Some(btn));
    assert_eq!(snapshot.node(btn).unwrap().parent(), Some(host));
    assert_eq!(
        p.document().node(host).unwrap().first_child(),
        Some(by_id(p.document(), "light"))
    );
    assert_eq!(
        p.click(&mut Clock::default(), btn, 1000000),
        Ok(Outcome::Normal)
    );
    run(
        &mut p,
        r#"
        if(clicks!=="inside host doc")throw 4;
        host.remove();
        if(shadow.isConnected || btn.getRootNode({composed:true})!==host)throw 5;
        document.body.append(host);
        btn.textContent="again";
    "#,
    );
    let next = p.snapshot_over(&memory, Some(&snapshot)).unwrap();
    assert_eq!(first(&snapshot, btn), "Hello");
    assert_eq!(first(&next, btn), "again");
}

#[test]
fn shadow_ancestors_cannot_be_moved_into_their_own_roots() {
    let mut p = page("<div id=host></div>", false);
    run(
        &mut p,
        r#"
        const host=document.getElementById("host"),root=host.attachShadow({mode:"open"});
        const outer=document.body, nested=document.createElement("x-child");
        root.appendChild(nested);
        const inner=nested.attachShadow({mode:"open"});
        for(const fn of [()=>root.appendChild(host),()=>inner.appendChild(host),
            ()=>inner.replaceChildren(outer),()=>host.attachShadow({mode:"open"}),
            ()=>outer.append(root),()=>inner.appendChild(root),
            ()=>document.createElement("input").attachShadow({mode:"open"})]) {
            let rejected=false;
            try{fn()}catch(e){rejected=true}
            if(!rejected)throw 1;
        }
        if(!nested.isConnected || !host.isConnected)throw 2;
        let calls="";
        class Child extends HTMLElement {
            disconnectedCallback(){calls+="-"}
            connectedCallback(){calls+="+"}
        }
        customElements.define("x-child",Child);
        host.remove();outer.appendChild(host);
        if(calls!=="+-+")throw 3;
    "#,
    );
    assert_eq!(p.listener_errors(), 0);
}

#[test]
fn shadow_sweep_keeps_related_wrappers_and_reclaims_unreferenced_roots() {
    let mut p = page("<main></main>", false);
    run(
        &mut p,
        r#"
        function make() {
            const host=document.createElement("div"), r=host.attachShadow({mode:"open"});
            const button=document.createElement("button");
            r.append(button);
            return button;
        }
        let held=make();
        function pressure(){for(let i=0;i<30;i++)make()}
        pressure();
    "#,
    );
    for _ in 0..4 {
        run(
            &mut p,
            r#"
            var ownerNow=held.getRootNode().host;
            if(ownerNow.shadowRoot.firstChild!==held)throw 1;
            pressure();
        "#,
        );
    }
}
