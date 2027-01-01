use super::*;

fn evaluate(p: &mut Page, source: &str) -> Outcome {
    let mut h = Clock::default();
    let mut out = p.run_script(&mut h, source.as_bytes(), 50_000).unwrap();
    while out == Outcome::Suspended {
        out = p.resume(&mut h, 50_000).unwrap();
    }
    out
}

#[test]
fn rerenders_reclaim_detached_listener_cycles_and_reuse_slots() {
    let mut p = page("<main id=list></main><button id=go>rotate</button>", false);
    let list = by_id(p.document(), "list");
    let go = by_id(p.document(), "go");
    let baseline = p.dom.tree.live_nodes();
    assert_eq!(
        evaluate(
            &mut p,
            r#"
        const list=document.getElementById("list");
        let step=0;
        function row(i){
            const item=document.createElement("article"),label=document.createElement("input");
            item.id="row"+i;
            item.append(label," body");
            label.value=String(step);
            item.peer=label; label.peer=item;
            item.addEventListener("click",()=>{label.value=item.id});
            return item;
        }
        function render(){
            const rows=[];
            step++;
            for(let i=0;i<24;i++)rows.push(row(i));
            list.replaceChildren(...rows);
        }
        render();
        document.getElementById("go").addEventListener("click",e=>{
            queueMicrotask(()=>{render()});
            e.preventDefault();
        });
    "#
        ),
        Outcome::Normal
    );
    let mut h = Clock::default();
    let old = p.document().node(list).unwrap().first_child().unwrap();
    let field = p.document().node(old).unwrap().first_child().unwrap();
    let memory = Budget::new(4 << 20).unwrap();
    p.snapshot(&memory).unwrap();
    for _ in 0..8 {
        let mut out = p.click(&mut h, go, 5000).unwrap();
        while out == Outcome::Suspended {
            out = p.resume(&mut h, 5000).unwrap();
        }
        assert_eq!(out, Outcome::Normal);
        assert!(p.default_prevented());
        assert_eq!(p.listener_errors(), 0);
        assert_eq!(p.dom.tree.live_nodes(), baseline + 72);
        assert_eq!(p.dom.controls.len(), 24);
        assert!(p.control(field).is_none());
        assert!(p.document().node(old).is_none());
        assert!(p.dirty());
        p.snapshot(&memory).unwrap();
    }
    assert!(p
        .document()
        .nodes()
        .any(|(id, _)| id.index() == old.index() && id.generation() != old.generation()));
    assert_eq!(
        evaluate(
            &mut p,
            r#"
        if(list.childElementCount!==24 || list.firstChild.firstChild.value!=="9")throw 1;
        list.firstChild.dispatchEvent(new Event("click"));
        if(list.firstChild.firstChild.value!=="row0")throw 2;
    "#
        ),
        Outcome::Normal
    );
}

#[test]
fn descendants_tokens_and_callbacks_keep_whole_detached_trees() {
    let mut p = page(
        "<main id=m><p id=a><i>first</i><b>second</b></p><span id=t></span><u id=r></u></main>",
        false,
    );
    let a = by_id(p.document(), "a");
    let t = by_id(p.document(), "t");
    let r = by_id(p.document(), "r");
    let baseline = p.dom.tree.live_nodes();
    assert_eq!(
        evaluate(
            &mut p,
            r#"
        const m=document.getElementById("m");
        let held,token,callback,seen="";
        function onReady(a,b){b.addEventListener("ready",()=>{seen=a.id})}
        function retain(r){return ()=>r}
        function detach(){
            const a=m.firstChild,b=a.lastChild,t=a.nextSibling,r=m.lastChild;
            b.expando=7;
            onReady(a,b);
            held=a.firstChild.firstChild;
            token=t.classList;
            callback=retain(r);
            m.replaceChildren();
        }
        function pressure(){
            for(let i=0;i<64;i++)document.createElement("i");
        }
        detach();
        Map.prototype.get=Map.prototype.set=Map.prototype.delete=null;
        window.Map=Object.setPrototypeOf=null;
        WeakMap.prototype.set=null;
        Set.prototype.forEach=null;
        window.Set=window.WeakMap=null;
        pressure();
    "#
        ),
        Outcome::Normal
    );
    assert_eq!(p.dom.tree.live_nodes(), baseline);
    for id in [a, t, r] {
        assert!(p.document().node(id).is_some());
    }
    assert_eq!(
        evaluate(
            &mut p,
            r#"
        const test=()=>{
            let a=held.parentNode.parentNode,b=a.lastChild;
            if(b.expando!==7 || b.textContent!=="second")throw 1;
            b.dispatchEvent(new Event("ready"));
            if(seen!=="a")throw 2;
            token.add("held");
            if(callback().id!=="r")throw 3;
        };
        test();
        held=callback=null;
        pressure();
    "#
        ),
        Outcome::Normal
    );
    for id in [a, r] {
        assert!(p.document().node(id).is_none());
    }
    assert!(p.document().node(t).is_some());
    assert_eq!(evaluate(&mut p, "token=null;pressure();"), Outcome::Normal);
    assert!(p.document().node(t).is_none());
    assert_eq!(p.dom.tree.live_nodes(), baseline - 7);
}

#[test]
fn collection_is_sliced_after_jobs_and_cancellation_closes_the_page() {
    let mut p = page("", false);
    let mut h = Clock::default();
    let source = br#"for(let i=0;i<64;i++) document.createElement("input"); throw 1;"#;
    let out = p.run_script(&mut h, source, u64::MAX).unwrap();
    assert_eq!(out, Outcome::Suspended);
    assert_eq!(p.collecting, Some(Outcome::Threw));
    let memory = Budget::new(2 << 20).unwrap();
    assert!(p.snapshot(&memory).is_err());
    assert_eq!(p.resume(&mut h, u64::MAX), Ok(Outcome::Threw));
    let out = p.run_script(&mut h, source, u64::MAX).unwrap();
    assert_eq!(out, Outcome::Suspended);
    h.stop = true;
    assert_eq!(p.resume(&mut h, 10), Err(Termination::Cancelled));
    assert!(p.snapshot(&memory).is_err());
}

#[test]
fn byte_pressure_reclaims_large_values_and_keeps_template_contents() {
    let mut p = page("<template id=t><p><i>nested</i></p></template>", false);
    let baseline = p.dom.tree.live_nodes();
    let t = by_id(p.document(), "t");
    let contents = p
        .document()
        .node(t)
        .unwrap()
        .element()
        .unwrap()
        .template_contents
        .unwrap();
    assert_eq!(
        evaluate(
            &mut p,
            r#"
        function allocate(){
            const node=document.createElement("input");
            node.value="x".repeat(262144);
        }
        allocate();
    "#
        ),
        Outcome::Normal
    );
    assert_eq!(p.dom.tree.live_nodes(), baseline);
    assert_eq!(p.dom.controls.len(), 0);
    assert!(p.document().node(contents).is_some());
    assert_eq!(
        evaluate(
            &mut p,
            r#"
        let saved=document.getElementById("t").content;
        document.getElementById("t").remove();
        document.createTextNode("x".repeat(300000));
    "#
        ),
        Outcome::Normal
    );
    assert!(p.document().node(t).is_some());
    assert!(p.document().node(contents).is_some());
    assert_eq!(
        evaluate(
            &mut p,
            r#"
            if(saved.querySelector("i").textContent!=="nested")throw 1;
            saved=null;
            document.createTextNode("x".repeat(300000));
            "#
        ),
        Outcome::Normal
    );
    assert!(p.document().node(t).is_none());
    assert!(p.document().node(contents).is_none());
    let remaining = p.dom.tree.live_nodes();
    for (expr, expected) in [
        (
            r#"document.createTextNode("x".repeat(300000))"#,
            Outcome::Normal,
        ),
        (
            r#"throw {e:document.createTextNode("x".repeat(300000))}"#,
            Outcome::Threw,
        ),
    ] {
        assert_eq!(evaluate(&mut p, expr), expected);
        assert_eq!(p.dom.tree.live_nodes(), remaining);
    }
}

#[test]
fn resource_errors_pin_detached_targets_through_startup() {
    let mut host = Clock::default();
    let b = Budget::new(32 << 20).unwrap();
    let html = r#"
        <script>
            let sent=false;
            function detach(){
                const target=document.getElementById("gone");
                target.addEventListener("error",()=>{sent=true});
                target.remove();
                for(let i=0;i<80;i++)document.createElement("i");
            }
            detach();
        </script>
        <script src=missing id=gone></script>
        <script>if(!sent)throw 1;</script>
    "#;
    let prepared = Session::prepare_classics(html, &b, &mut host, true)
        .unwrap()
        .unwrap();
    let mut session = prepared
        .start(
            EngineOptions {
                hash_key: [4, 5],
                stress: false,
                verify: true,
                print: false,
            },
            &mut host,
        )
        .unwrap();
    assert_eq!(session.errors(), 0);
    let doc = session.snapshot(&Budget::new(2 << 20).unwrap()).unwrap();
    assert!(!doc.nodes().any(|(_, n)| n
        .element()
        .is_some_and(|e| e.attribute("id") == Some("gone"))));
}

#[test]
fn refused_publication_preserves_control_only_changes() {
    let mut p = page("<input id=x>", false);
    let b = Budget::new(2 << 20).unwrap();
    let old = p.snapshot_over(&b, None).unwrap();
    run(&mut p, "document.getElementById('x').value='after'");
    assert!(p.dirty());
    assert_eq!(p.dom.tree.record_count(), 0);
    let spare = b.charge(b.limit() - b.used()).unwrap();
    assert!(p.snapshot_over(&b, Some(&old)).is_err());
    assert!(p.dirty());
    drop(spare);
    p.snapshot_over(&b, Some(&old)).unwrap();
    assert!(!p.dirty());
}

#[test]
fn snapshot_over_is_atomic_and_keeps_the_old_tree_independent() {
    let mut p = page("<p id=x>before</p>", false);
    let b = Budget::new(2 << 20).unwrap();
    let old = p.snapshot_over(&b, None).unwrap();
    let id = by_id(&old, "x");
    run(&mut p, "document.getElementById('x').textContent='after'");
    let spare = b.charge(b.limit() - b.used()).unwrap();
    assert!(p.snapshot_over(&b, Some(&old)).is_err());
    assert!(p.dirty());
    drop(spare);
    let new = p.snapshot_over(&b, Some(&old)).unwrap();
    assert!(!p.dirty());
    assert_eq!(first(&old, id), "before");
    assert_eq!(first(&new, id), "after");
}
