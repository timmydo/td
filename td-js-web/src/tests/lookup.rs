use super::*;

#[test]
fn tree_walker_finds_focusable_descendants_in_both_directions() {
    let mut p = page(
        "<main id='r'>t<section><div id=prune><button id=bad></button></div>\
         <button id=one></button><aside><button id=two></button></aside></section>\
         <section><a id=three><b id=four></b></a></section></main><button id=out></button>",
        false,
    );
    run(
        &mut p,
        r#"
        const F=NodeFilter, el=id=>document.getElementById(id), r=el("r");
        let visited=0;
        const filter={acceptNode(node){
            if(this!==filter || node.nodeType!==1 || node.id==="bad")throw 1;
            visited++;
            return node.id==="prune"?F.FILTER_REJECT:node.id?F.FILTER_ACCEPT:F.FILTER_SKIP;
        }};
        const w=document.createTreeWalker(r,F.SHOW_ELEMENT,filter);
        if(!(w instanceof TreeWalker) || w.root!==r || w.currentNode!==r ||
           w.whatToShow!==1 || w.filter!==filter || visited!==0)throw 2;
        if(w.firstChild()!==el("one") || w.nextSibling()!==el("two") ||
           w.nextSibling()!==el("three") || w.nextSibling()!==null ||
           w.currentNode!==el("three"))throw 3;
        if(w.lastChild()!==el("four") || w.previousSibling()!==null ||
           w.parentNode()!==el("three") || w.previousSibling()!==el("two") ||
           w.parentNode()!==r || w.parentNode()!==null)throw 4;
        const forward=[], reverse=[];
        for(let x=w.nextNode();x;x=w.nextNode())forward.push(x.id);
        for(let x=w.previousNode();x;x=w.previousNode())reverse.push(x.id);
        if(forward.join()!=="one,two,three,four" || reverse.join()!=="three,two,one,r")throw 5;
        if(w.lastChild()!==el("three") || w.lastChild()!==el("four"))throw 6;
        w.currentNode=el("one");
        if(w.previousNode()!==r || w.previousNode()!==null)throw 7;
    "#,
    );
}

#[test]
fn node_filter_and_walkers_are_not_data_records() {
    let mut p = page("<main>live</main>", false);
    run(
        &mut p,
        r#"
        const F=NodeFilter;
        if(typeof F!=="function" || F.name!=="NodeFilter" || F.length!==0 || "prototype" in F)throw 1;
        for(const action of [()=>F(),()=>new F()]){
            let failed=false;
            try{action()}catch(e){failed=e instanceof TypeError}
            if(!failed)throw 2;
        }
        const d=Object.getOwnPropertyDescriptor(F,"FILTER_REJECT");
        if(!d.enumerable || d.configurable || d.writable || d.value!==2)throw 3;
        const walk=()=>document.createTreeWalker(document,F.SHOW_TEXT);
        for(const value of [F,walk(),Object.setPrototypeOf(walk(),null),
                           Object.setPrototypeOf(walk(),Object.prototype)]){
            let failed=false;
            try{structuredClone(value)}catch(e){failed=e.name==="DataCloneError"}
            if(!failed)throw 4;
        }
    "#,
    );
}

#[test]
fn tree_walkers_do_not_leak_across_fragments_or_inert_documents() {
    let mut p = page(
        "<main>live<template id=t><div>inert</div></template></main>",
        false,
    );
    run(
        &mut p,
        r#"
        const F=NodeFilter, main=document.querySelector("main");
        const shadow=main.attachShadow({mode:"open"});
        shadow.innerHTML="<div>shadow</div>";
        const w=document.createTreeWalker(main,F.SHOW_TEXT);
        if(w.nextNode().data!=="live" || w.nextNode()!==null)throw 1;
        const own=document.createTreeWalker(shadow,F.SHOW_TEXT);
        if(own.nextNode().data!=="shadow" || own.nextNode()!==null)throw 6;
        const up=document.createTreeWalker(shadow);
        if(up.firstChild()!==shadow.firstChild || up.parentNode()!==shadow ||
           up.parentNode()!==null || up.nextSibling()!==null)throw 7;
        const f=document.getElementById("t").content;
        const sub=document.createTreeWalker(f,F.SHOW_TEXT);
        if(sub.nextNode().data!=="inert" || sub.nextNode()!==null || sub.parentNode()!==null)throw 2;
        const other=new DOMParser().parseFromString("<main>other</main>","text/html");
        const walk=other.createTreeWalker(other,F.SHOW_TEXT);
        if(walk.nextNode().data!=="other" || walk.currentNode.ownerDocument!==other ||
           walk.nextNode()!==null)throw 3;
        let first=true;
        const filter={acceptNode(n){
            if(first) {
                first=false;
                return {valueOf(){return nested.firstChild()}};
            }
            return F.FILTER_ACCEPT;
        }};
        const nested=document.createTreeWalker(main,-1,filter);
        let failed=false;
        try{nested.firstChild()}catch(e){failed=e.name==="InvalidStateError"}
        if(!failed || nested.firstChild()!==main.firstChild)throw 4;
        if(Object.prototype.toString.call(nested)!=="[object TreeWalker]")throw 5;
    "#,
    );
}

#[test]
fn tree_walker_uses_live_links_and_node_types_even_when_shadowed() {
    let mut p = page("<main id=r><!--x--><b>one</b><i>two</i></main>", false);
    run(
        &mut p,
        r#"
        const F=NodeFilter,r=document.getElementById("r");
        const w=document.createTreeWalker(r);
        if(w.whatToShow!==4294967295 || w.whatToShow!==F.SHOW_ALL || w.filter!==null)throw 1;
        const comment=w.nextNode();
        if(comment.nodeType!==8 || w.nextNode().localName!=="b")throw 2;
        const first=w.currentNode;
        Object.defineProperty(first,"nextSibling",{value:null});
        Object.defineProperty(first,"nodeType",{value:4});
        if(w.nextSibling().localName!=="i")throw 3;
        const text=document.createTreeWalker(r,F.SHOW_TEXT|F.SHOW_COMMENT,node=>{
            if(node===comment)node.remove();
            return F.FILTER_ACCEPT;
        });
        if(text.nextNode()!==comment || text.nextNode()!==null)throw 4;
        text.currentNode=r;
        if(text.firstChild().nodeValue!=="one")throw 5;
        first.appendChild(document.createTextNode("extra"));
        if(text.nextNode().nodeValue!=="extra" || text.nextNode().nodeValue!=="two")throw 6;
        const f=document.createDocumentFragment();
        f.appendChild(first);
        const fw=document.createTreeWalker(f,F.SHOW_ELEMENT);
        if(fw.nextNode()!==first || fw.nextNode()!==null || fw.parentNode()!==null)throw 7;
        const doc=document.createTreeWalker(document,F.SHOW_DOCUMENT|F.SHOW_ELEMENT);
        if(doc.firstChild()!==document.documentElement || doc.parentNode()!==document)throw 8;
    "#,
    );
}

#[test]
fn tree_walker_resets_filters_after_exception_and_checks_receivers() {
    let mut p = page("<main><b></b></main>", false);
    run(
        &mut p,
        r#"
        const F=NodeFilter,r=document.querySelector("main");
        let attempts=0;
        const w=document.createTreeWalker(r,1,function(n) {
            "use strict";
            if(this!==undefined)throw 1;
            if(++attempts===1)return w.nextNode();
            if(attempts===2)throw 42;
            return 65537;
        });
        let caught=0;
        try{w.firstChild()}catch(e){if(e instanceof DOMException && e.name==="InvalidStateError")caught++}
        try{w.firstChild()}catch(e){if(e===42)caught++}
        if(w.currentNode!==r || w.firstChild()!==r.firstChild || caught!==2)throw 2;
        for(const act of [()=>new TreeWalker(),()=>document.createTreeWalker(),
            ()=>document.createTreeWalker({}),()=>document.createTreeWalker(r,1,0),
            ()=>document.createTreeWalker(r,1,{}).firstChild(),()=>{w.currentNode=null},
            ()=>w.nextNode.call({}),()=>document.createTreeWalker.call({},r)]) {
            try{act()}catch(e){if(e instanceof TypeError)caught++}
        }
        if(caught!==10 || w.currentNode!==r.firstChild)throw 3;
        if(document.createTreeWalker(r,0,()=>{throw 4}).nextNode()!==null)throw 5;
    "#,
    );
}

#[test]
fn dom_walks_do_not_cross_the_binding_per_node() {
    use crate::dom::counted::CALLS;
    let mut p = page(
        &format!(
            "<main>{}{}<i id=leaf></i>",
            "<p>plain</p>".repeat(1000),
            "<div>".repeat(150)
        ),
        false,
    );
    run(
        &mut p,
        r#"
        const leaf=document.getElementById("leaf");
        const changes=new MutationObserver(()=>{});
        changes.observe(document.body,{attributes:true,subtree:true});
    "#,
    );
    CALLS.set(0);
    run(
        &mut p,
        r#"
        customElements.define("x-missing",class extends HTMLElement {});
        if(!document.body.contains(leaf) || leaf.getRootNode()!==document || !leaf.isConnected)throw 1;
        leaf.id="changed";
        if(changes.takeRecords()[0].target!==leaf)throw 2;
    "#,
    );
    let calls = CALLS.get();
    println!("registration, roots, containment and one observed mutation: {calls} binding calls");
    assert!(calls < 120, "{calls}");
}

#[test]
fn dom_walks_preserve_shadow_order_and_light_tree_observation() {
    let mut p = page(
        "<div id=host><x-test id=light></x-test></div><x-test id=after></x-test>",
        false,
    );
    run(
        &mut p,
        r#"
        let log="";
        const host=document.getElementById("host"), shadow=host.attachShadow({mode:"open"});
        shadow.innerHTML="<section><x-test id=shadow></x-test></section>";
        const inner=shadow.firstChild.attachShadow({mode:"open"});
        inner.innerHTML="<x-test id=nested></x-test>";
        const child=inner.firstChild;
        const changes=new MutationObserver(()=>{});
        changes.observe(host,{subtree:true,attributes:true});
        class Item extends HTMLElement {
            connectedCallback(){log+="+"+this.id}
            disconnectedCallback(){log+="-"+this.id}
        }
        customElements.define("x-test",Item);
        if(log!=="+nested+shadow+light+after")throw 1;
        child.setAttribute("title","hidden");
        if(host.contains(child) || shadow.contains(child) || !inner.contains(child) ||
           changes.takeRecords().length || child.getRootNode()!==inner ||
           child.getRootNode({composed:true})!==document)throw 2;
        host.remove();
        if(log!=="+nested+shadow+light+after-nested-shadow-light" ||
           child.getRootNode({composed:true})!==host || child.isConnected)throw 3;
        document.body.appendChild(host);
        if(log!=="+nested+shadow+light+after-nested-shadow-light+nested+shadow+light")throw 4;
    "#,
    );
}
use crate::dom::counted::{COLLIDE, PROBED};

#[test]
fn a_querys_answer_does_not_depend_on_how_many_elements_there_are() {
    let mut p = page(
        &format!(
            "<ul>{}</ul>{}<b class=x>last</b>",
            "<li></li>".repeat(2000),
            "<br>".repeat(45_000)
        ),
        false,
    );
    run(
        &mut p,
        r#"
        const count=s=>document.querySelectorAll(s).length;
        if(count("li:first-child")!==1 || count("li:nth-child(odd)")!==1000) throw 1;
        if(count("li:nth-last-of-type(2n)")!==1000) throw 2;
        if(count("input,button,textarea,select")!==0) throw 3;
        if(document.querySelector(".x").textContent!=="last") throw 4;
    "#,
    );
}

/// How many slices of `fuel` a script takes, near enough while no one
/// call charges as much: what it charges past a slice's end is lost.
fn slices(p: &mut Page, source: &str, fuel: u64) -> usize {
    let mut h = Clock::default();
    let mut out = p.run_script(&mut h, source.as_bytes(), fuel).unwrap();
    let mut count = 1;
    while out == Outcome::Suspended {
        out = p.resume(&mut h, fuel).unwrap();
        count += 1;
    }
    assert_eq!(out, Outcome::Normal, "{source}");
    count
}

#[test]
fn wide_attribute_lists_cost_fuel_on_a_fresh_script_without_a_source() {
    let [narrow, wide] = [0, 512].map(|n| {
        let mut p = page("<body></body>", false);
        run(
            &mut p,
            &format!(
                "const s=document.createElement('script');
           for(let i=0;i<{n};i++)s.setAttribute('data-'+i,'');"
            ),
        );
        slices(
            &mut p,
            "for(let i=0;i<200;i++)document.body.append(s)",
            20_000,
        )
    });
    assert!(wide > narrow, "narrow {narrow}, wide {wide}");
}

#[test]
fn wide_forms_cost_fuel_when_the_controls_lookup_changes_owner() {
    let [narrow, wide] = [0, 512].map(|n| {
        let mut p = page("<form></form><form></form>", false);
        run(
            &mut p,
            &format!(
                "const [a,b]=document.getElementsByTagName('form');
           for(let i=0;i<{n};i++)for(const f of [a,b])f.setAttribute('data-'+i,'');"
            ),
        );
        slices(
            &mut p,
            "for(let i=0;i<200;i++){a.elements.length;b.elements.length;}",
            20_000,
        )
    });
    assert!(wide > narrow, "narrow {narrow}, wide {wide}");
}

#[test]
fn repeated_lookups_do_not_walk_the_document_again() {
    let mut pages = [100, 10_000].map(|count| {
        let markup = format!(
            "<form id=f>{}</form>{}<p id=last class=last>last</p>",
            "<label>x<input name=n></label>".repeat(100),
            "<p class=c>text</p>".repeat(count)
        );
        page(&markup, false)
    });
    let mut most = 0;
    for (each, source) in [
        (
            "matches",
            "const e=document.getElementById('last');let n=0;
             for(let i=0;i<500;i++){if(e.matches('p.last'))n++;e.className=i%2?'last':'last b';}
             if(n!==500)throw 1;",
        ),
        (
            "getElementById",
            "let n=0,b=document.body;for(let i=0;i<500;i++){
             if(document.getElementById('last').localName==='p')n++;
             b.append(b.firstChild);}
             if(n!==500)throw 1;",
        ),
        (
            "querySelector on a detached tree",
            "let n=0;for(let i=0;i<500;i++){const d=document.createElement('div');
             d.append(document.createElement('b'));if(d.querySelector('b'))n++;}
             if(n!==500)throw 1;",
        ),
        (
            "form.elements",
            "const a=document.getElementById('f').elements;let n=0;
             for(let k=0;k<5;k++)for(let i=0;i<a.length;i++){if(a[i].checked===false)n++;a[i].title='t';}
             if(n!==500)throw 1;",
        ),
        (
            "a detached form's elements",
            "const f=document.createElement('form');
             for(let i=0;i<500;i++)f.append(document.createElement('input'));
             let n=0;for(const e of f.elements)n++;for(let i=0;i<500;i++)if(f.elements[i])n++;
             if(n!==1000)throw 1;",
        ),
        (
            "form.elements without room to keep the index",
            "const hold=new ArrayBuffer(ROOM),a=document.getElementById('f').elements;let n=0;
             for(let k=0;k<5;k++)for(let i=0;i<a.length;i++)if(a[i].checked===false)n++;
             if(n!==500 || !hold.byteLength)throw 1;",
        ),
    ] {
        let [small, large] = pages.each_mut().map(|p| {
            // All but two megabytes of the page's budget.
            let budget = p.dom.tree.budget();
            let room = budget.limit() - budget.used() - (2 << 20);
            let source = source.replace("ROOM", &room.to_string());
            let count = slices(p, &format!("(()=>{{{source}}})()"), 100_000);
            assert!(!p.dom.keeps_lookups(), "{each}");
            count
        });
        println!("{each}: {small} slices, and {large} on a page of 20,000 nodes");
        most = most.max(large.saturating_sub(small));
    }
    // A few walks more, not one a call, some 200 slices.
    assert!(most <= 8, "{most}");
}

#[test]
fn lookups_see_every_edit_at_once() {
    let mut p = page(
        r#"<div id=a class=x><p id=p>one<i id=i class=x></i></p><p id=q></p></div>
        <form id=f><input id=one><fieldset id=set><button id=two></button></fieldset></form>
        <input id=three form=f><form id=g><select id=four></select></form><b id=b></b>
        <template id=t><u id=u></u></template>"#,
        false,
    );
    slices(
        &mut p,
        r#"
        try{
        const d=document;
        // What the lookups must give, by walking.
        const under=(n,out=[])=>{
            for(let c=n.firstChild;c;c=c.nextSibling){if(c.nodeType===1){out.push(c);under(c,out);}}
            return out;
        };
        const all=()=>under(d);
        const ids=["a","p","i","q","f","one","set","two","three","g","four","b","t","u","new","z",""];
        const formOf=e=>{
            if(e.hasAttribute("form")){
                const f=all().find(x=>x.id===e.getAttribute("form"));
                return all().includes(e) && f?.localName==="form"?f:null;
            }
            for(let p=e.parentElement;p;p=p.parentElement)if(p.localName==="form")return p;
            return null;
        };
        const same=(x,y,what)=>{
            if(x.length!==y.length || !y.every((e,i)=>x[i]===e))
                throw what+": "+[...x].map(e=>e.id)+" not "+y.map(e=>e.id);
        };
        let checks=0;
        function check(what){
            const list=all();
            for(const id of ids)
                if(d.getElementById(id)!==(id && list.find(e=>e.id===id) || null))throw what+" id "+id;
            same(d.querySelectorAll(".x"),list.filter(e=>e.classList.contains("x")),what+" class");
            same(d.querySelectorAll("p:empty"),
                 list.filter(e=>e.localName==="p" && !e.firstElementChild && !e.textContent),what+" empty");
            same(d.querySelectorAll(":first-child:not(html)"),
                 list.filter(e=>e.parentElement && e.parentElement.firstElementChild===e),what+" first");
            for(const f of [formA,formG,loose]){
                const top=list.includes(f)?list:under(f.getRootNode());
                same(f.elements,top.filter(e=>["input","button","select","textarea"].includes(e.localName)
                    && formOf(e)===f),what+" form "+f.id);
                if(f.elements.length && f.elements[0]!==f.elements.item(0))throw what+" item";
                if(f.elements[99]!==undefined || f.elements.item(99)!==null)throw what+" past the end";
            }
            checks++;
        }
        const by=id=>d.getElementById(id), make=(name,id,cls)=>{
            const e=d.createElement(name);
            if(id)e.id=id;
            if(cls)e.className=cls;
            return e;
        };
        const formA=by("f"), formG=by("g"), loose=make("form","loose");
        const wrap=make("div");
        wrap.append(loose);
        loose.append(make("input"));
        check("start");
        const a=by("a"),p=by("p"),i=by("i"),q=by("q"),b=by("b"),one=by("one"),two=by("two"),three=by("three");
        const steps=[
            ()=>a.appendChild(make("b","new","x")),
            ()=>a.insertBefore(make("p","z","x"),p),
            ()=>a.insertBefore(by("new"),a.firstChild),
            ()=>a.removeChild(by("z")),
            ()=>{a.insertBefore(make("p","z"),q);q.remove();},
            ()=>a.replaceChildren(q,p),
            ()=>q.append("text"),
            ()=>{q.firstChild.data="";},
            ()=>{q.firstChild.data="more";},
            ()=>{q.textContent="";},
            ()=>{p.firstChild.data="two";},
            ()=>{q.textContent="again";},
            ()=>{q.innerHTML="<b id=new class=x></b><i id=z></i>";},
            ()=>{by("z").outerHTML="<p id=z></p><p class=x></p>";},
            ()=>q.insertAdjacentHTML("afterbegin","<i id=i class=x></i>"),
            ()=>q.prepend(make("i","z")),
            ()=>a.insertBefore(make("i","new"),q),
            ()=>a.insertBefore(make("i","i"),q.nextSibling),
            ()=>{q.outerHTML="<p id=q class=x></p>";},
            ()=>i.remove(),
            ()=>{b.id="new";},
            ()=>b.setAttribute("id","z"),
            ()=>b.removeAttribute("id"),
            ()=>b.toggleAttribute("id"),
            ()=>b.toggleAttribute("id"),
            ()=>{b.id="b";},
            ()=>{b.classList.add("x");},
            ()=>{b.className="";},
            // A form's controls: moved, made, gone, and owned by id.
            ()=>formA.append(make("button")),
            ()=>formG.append(one),
            ()=>loose.append(two),
            ()=>loose.firstChild.remove(),
            ()=>{formA.id="other";},
            ()=>{formG.id="f";},
            ()=>{formG.id="g";formA.id="f";},
            ()=>a.append(make("form","f")),
            ()=>a.prepend(make("p","f")),
            ()=>by("f").remove(),
            ()=>three.remove(),
            ()=>formA.append(three),
            ()=>wrap.append(three),
            ()=>b.append(wrap),
            ()=>wrap.remove(),
            ()=>formG.remove(),
            ()=>b.append(formG),
            ()=>a.append(d.createTextNode("t"),make("u","u")),
            ()=>d.body.replaceChildren(),
            ()=>d.body.append(formA,a),
        ];
        for(const step of steps){step();check(String(step));}
        if(checks!==steps.length+1)throw "checks";
        // Many of one id, then the first of them again as the others go.
        const many=[];
        for(let n=0;n<30;n++){const e=make("i","many");many.push(e);d.body.append(e);}
        for(const e of many){if(by("many")!==e)throw "many";e.remove();}
        if(by("many"))throw "none";
        // The table grows, over ids since changed.
        for(let n=0;n<300;n++)d.body.append(make("i","n"+n));
        for(let n=0;n<300;n+=3)by("n"+n).id="m"+n;
        for(let n=0;n<300;n++){
            const e=by("n"+n);
            if(n%3?e?.id!=="n"+n:e!==null || by("m"+n)?.id!=="m"+n)throw "grown "+n;
        }
        }catch(e){document.documentElement.title=String(e);}
    "#,
        u64::MAX / 4,
    );
    let doc = p.document();
    let html = doc.nodes().find_map(|(_, n)| n.element());
    assert_eq!(html.and_then(|e| e.attribute("title")), None);
}

#[test]
fn lookups_hold_nothing_once_their_task_ends() {
    let mut p = page("<p id=p class=c>text</p><form id=f><input></form>", false);
    let mut h = Clock::default();
    for (source, end) in [
        ("", Outcome::Normal),
        ("throw 1;", Outcome::Threw),
        (
            "Promise.resolve().then(()=>d.querySelector('b'));",
            Outcome::Normal,
        ),
    ] {
        let source = format!(
            "{{const d=document;d.getElementById('p').matches('.c');d.getElementById('p');
             d.getElementById('f').elements[0].title='t';{source}}}"
        );
        let mut out = p.run_script(&mut h, source.as_bytes(), 1).unwrap();
        let mut kept = 0;
        while out == Outcome::Suspended {
            kept += usize::from(p.dom.keeps_lookups());
            out = p.resume(&mut h, 1).unwrap();
        }
        assert_eq!(out, end, "{source}");
        assert!(kept > 0, "{source}");
        assert!(!p.dom.keeps_lookups(), "{source}");
    }
}

#[test]
fn the_id_table_is_as_large_as_the_ids_there_are() {
    let markup = "<i id></i>".repeat(40) + "<p id=a></p><p id=keep></p>";
    let mut p = page(&markup, false);
    let mut h = Clock::default();
    let source = b"{const d=document,e=d.getElementById('a'),keep=d.getElementById('keep');
        d.getElementById('a');
        for(let i=0;i<5000;i++){
            e.id='x'+i;
            if(i%100===0){
                if(d.getElementById('x'+i)!==e || i && d.getElementById('x'+(i-1)))throw 1;
                e.id='';e.toggleAttribute('id');e.toggleAttribute('id');
                if(d.getElementById('x'+i) || d.getElementById('keep')!==keep)throw 2;
            }
        }
        if(d.getElementById('x4999')!==e)throw 3;}";
    let mut out = p.run_script(&mut h, source, 10_000).unwrap();
    let mut most = 0;
    while out == Outcome::Suspended {
        most = most.max(p.dom.id_slots());
        out = p.resume(&mut h, 10_000).unwrap();
    }
    assert_eq!(out, Outcome::Normal);
    println!("{most} slots for two ids");
    assert!((1..=64).contains(&most), "{most}");
}

/// Counts the deadline's readings, one a node of a walk.
struct Polls(usize);
impl PageHost for Polls {}
impl Host for Polls {
    fn now(&mut self) -> u64 {
        self.0 += 1;
        0
    }
    fn deadline(&self) -> Option<u64> {
        Some(1)
    }
    fn cancelled(&self) -> bool {
        false
    }
    fn wall_time_ms(&mut self) -> i64 {
        0
    }
    fn print(&mut self, _: StrView<'_>) {}
    fn random_u64(&mut self) -> u64 {
        42
    }
    fn allow_compile_strings(&self) -> bool {
        false
    }
}

/// The nodes walked and the slots of the id table probed by a script with
/// `by`, getElementById.
fn work(p: &mut Page, source: &str) -> (usize, usize) {
    let mut h = Polls(0);
    PROBED.set(0);
    let source = format!("{{const by=id=>document.getElementById(id);{source}}}");
    assert_eq!(
        p.run_script(&mut h, source.as_bytes(), u64::MAX / 4),
        Ok(Outcome::Normal),
        "{source}"
    );
    (h.0, PROBED.get() as usize)
}

fn ids(count: usize) -> String {
    (0..count).map(|n| format!("<i id=n{n}></i>")).collect()
}

#[test]
fn the_id_table_is_made_by_as_much_walking_as_it_costs() {
    let count = 20_000;
    let mut p = page(&ids(count), false);
    // Near the front it never is.
    let (walked, probed) = work(
        &mut p,
        "for(let i=0;i<1000;i++)if(by('n1').id!=='n1')throw 1;",
    );
    println!("near: {walked} walked, {probed} probed");
    assert!(walked < 20_000 && probed == 0, "{walked} {probed}");
    // The third lookup of none makes it, both passes reading the deadline.
    let [two, three] = [2, 3].map(|n| {
        let source = format!("for(let i=0;i<{n};i++)if(by('none'))throw 1;");
        work(&mut p, &source).0
    });
    println!("making: {} read", three - two);
    assert!((2 * count..2 * count + 100).contains(&(three - two)));
    // Two walks and the table's two, each reading the deadline, and then
    // none for any id, there or not, past the few readings of a call.
    let (walked, probed) = work(
        &mut p,
        "for(let i=0;i<20000;i+=7)if(by('n'+(19999-i)).id!=='n'+(19999-i)||by('none'+i))throw 1;",
    );
    println!("far: {walked} walked, {probed} probed");
    assert!((4 * count..6 * count).contains(&walked), "{walked}");
    assert!((count..3 * count).contains(&probed), "{probed}");
}

#[test]
fn a_task_without_room_for_the_id_table_goes_on_walking() {
    // The table would take 65,536 slots of twelve bytes; 100 KiB are left.
    let count = 20_000;
    let mut p = page(&ids(count), false);
    let budget = p.dom.tree.budget();
    let room = budget.limit() - budget.used() - (100 << 10);
    let source = format!(
        "const hold=new ArrayBuffer({room});
         for(let i=0;i<100;i++)if(by('n19999').localName!=='i')throw 1;
         if(!hold.byteLength)throw 2;"
    );
    let (walked, probed) = work(&mut p, &source);
    println!("{walked} walked");
    assert_eq!(probed, 0, "it had room");
    // Its one try counted the ids.
    assert!((101 * count..103 * count).contains(&walked), "{walked}");
}

#[test]
fn an_id_looked_up_after_each_change_is_seldom_walked_for() {
    let count = 2000;
    let mut p = page(&("<b></b>".repeat(count) + "<i id=x></i>"), false);
    let (walked, _) = work(
        &mut p,
        "const e=by('x');for(let i=0;i<2000;i++){e.id='x'+i;if(by('x'+i)!==e)throw 1;}",
    );
    println!("{walked} walked for 2,000 changes and lookups");
    // Four walks each time the table's 64 slots are half full.
    assert!(walked < 2000 * count / 5, "{walked}");
}

#[test]
fn elements_of_one_id_each_cost_the_id_table_a_step() {
    let count = 100_000;
    let markup = "<i id=first></i>".to_owned() + &"<i id=a></i>".repeat(count) + "<i id=last></i>";
    let mut p = page_within(&markup, false, 256 << 20);
    let (walked, probed) = work(
        &mut p,
        "const a=by('a'),last=by('last');
         for(let i=0;i<500;i++)
             if(by('a')!==a||by('last')!==last||by('none')||by('first')!==a.previousSibling)throw 1;
         for(let i=0,e=last;i<500;i++){
             e=e.previousSibling;
             e.id='b';if(by('b')!==e)throw 2;
             e.id='a';if(by('a')!==a||by('b'))throw 3;
         }",
    );
    println!("{walked} walked, {probed} probed for {count} of one id");
    assert!(walked < 5 * count, "{walked}");
    assert!(probed < 2 * count, "{probed}");
}

#[test]
fn ids_that_collide_cost_the_id_table_no_more_than_its_probes() {
    let count = 20_000;
    let mut p = page(&ids(count), false);
    COLLIDE.set(true);
    let (walked, probed) = work(
        &mut p,
        "const last=by('n19999');by('none');
         for(let i=0;i<50;i++){
             const at='n'+i*399;
             if(by(at)?.id!==at||by('none'+i)||by('n19999')!==last)throw 1;
         }
         for(let i=0;i<5000;i++)last.id='x'+i;
         if(by('n19999')||by('x4998')||by('x4999')!==last)throw 2;",
    );
    println!("{walked} walked, {probed} probed for {count} colliding");
    let (entries, lookups) = (count + 5000, 155);
    assert!(probed <= 32 * (entries + lookups), "{probed}");
    // The table's two walks past one a lookup.
    assert!(walked <= (lookups + 2) * (count + 9), "{walked}");
}

#[test]
fn a_query_that_throws_leaves_no_index_too_large_to_keep() {
    // The index is some 800 KiB; two megabytes are left.
    let mut p = page(&("<i></i>".repeat(20_000) + "<u></u>"), false);
    let budget = p.dom.tree.budget();
    let room = budget.limit() - budget.used() - (2 << 20);
    for query in ["querySelectorAll", "querySelector", "matches", "closest"] {
        let source = format!(
            "{{const hold=new ArrayBuffer({room}),last=document.body.lastChild;let threw=0;
             const on='{query}'[0]==='q'?document:last;
             const list=Array(12).fill('b ~ u').join();
             try{{on['{query}'](list)}}catch(e){{threw=e instanceof RangeError?1:2}}
             if(threw!==1)throw threw;
             for(let i=0;i<20000;i++);
             if(!hold.byteLength)throw 3;}}"
        );
        let mut h = Clock::default();
        let mut out = p.run_script(&mut h, source.as_bytes(), 1000).unwrap();
        let mut kept = Vec::new();
        while out == Outcome::Suspended {
            kept.push(p.dom.keeps_index());
            out = p.resume(&mut h, 1000).unwrap();
        }
        assert_eq!(out, Outcome::Normal, "{query}");
        assert!(
            kept.len() > 20 && !kept.contains(&true),
            "{query}: {kept:?}"
        );
    }
}

#[test]
fn tag_collections_follow_moves_without_treating_names_as_selectors() {
    let mut p = page(
        "<link id=a><link id=b><body><svg><linearGradient/></svg><template><link></template>",
        false,
    );
    run(
        &mut p,
        r#"
        const links = document.getElementsByTagName('LiNK');
        const head=document.head, a=document.getElementById('a'), b=document.getElementById('b');
        if(!(links instanceof HTMLCollection) || links.length!==2 || links[0]!==a ||
            links.item(1)!==b || links.namedItem("b")!==b || links.a!==a) throw 1;
        if(links.item(2)!==null || links[2]!==undefined || links.namedItem("")!==null) throw 2;
        const inside=head.getElementsByTagName('*');
        if(inside.length!==2 || head.getElementsByTagName('head').length)throw 3;
        if(document.getElementsByTagName('link,body').length ||
           document.getElementsByTagName('linearGradient').length!==1 ||
           document.getElementsByTagName('lineargradient').length)throw 4;
        document.body.append(a);
        if(links[0]!==b || inside.length!==1 || [...links][1]!==a)throw 5;
        b.remove();
        if(inside.length || links.length!==1 || links.b!==undefined)throw 6;
        a.id='other';
        if(links.namedItem('a') || links.namedItem('other')!==a)throw 7;
        const detached=document.createElement('main');
        detached.append(a);
        globalThis.kept=detached.getElementsByTagName('link');
        if(links.length || kept.length!==1)throw 8;
    "#,
    );
    run(&mut p, "if(kept[0].id!=='other')throw 9");
}

#[test]
fn loader_marks_are_ordered_and_clearable() {
    let mut p = page("", false);
    run(
        &mut p,
        r#"
        const a=performance.mark('entry');
        const b=performance.mark('before',{startTime:0});
        const detail={n:1};
        const c=performance.mark('entry',{detail});
        detail.n=2;
        if(a.detail!==null || c.detail.n!==1)throw 6;
        try{performance.mark('bad',{detail:()=>1});throw 7}
        catch(e){if(e.name!=="DataCloneError")throw e}
        if(a.name!=='entry' || a.entryType!=='mark' || a.duration!==0 ||
           a.startTime!==performance.now() || b.startTime!==0)throw 1;
        if(performance.getEntriesByName('entry')[1]!==c ||
           performance.getEntriesByType('mark').length!==3)throw 2;
        performance.clearMarks('entry');
        if(performance.getEntries().length!==1 || performance.getEntries()[0]!==b)throw 3;
        performance.clearMarks();
        if(performance.getEntries().length)throw 4;
        let failed=0;
        for(const f of [()=>performance.mark(),()=>performance.mark.call({},'x'),
                        ()=>performance.mark('x',{startTime:-1}),
                        ()=>performance.mark('x',{startTime:Infinity}),
                        ()=>performance.mark('x',{startTime:NaN})]){
            try{f()}catch(e){if(e instanceof TypeError)failed++}
        }
        if(failed!==5)throw 5;
    "#,
    );
}

#[test]
fn measures_use_marks_clock_and_options_and_share_the_timeline() {
    let mut p = page("", false);
    run(
        &mut p,
        r#"
        const p=performance;
        const first=p.mark('load',{startTime:1});
        const start=p.mark('load',{startTime:5});
        const end=p.mark('ready',{startTime:12});
        const span=p.measure('load','load','ready');
        const detail={nested:{v:1}};
        const part=p.measure('part',{start:'load',duration:3,detail});
        detail.nested.v=2;
        if(span.entryType!=='measure'||span.name!=='load'||span.startTime!==5||
           span.duration!==7||span.detail!==null||part.startTime!==5||
           part.duration!==3||part.detail.nested.v!==1)throw 1;
        const other=p.measure('part',{duration:2,end:'ready'});
        const reversed=p.measure('reverse',{start:11,end:8});
        const early=p.measure('early',undefined,'load');
        const current=p.measure('current');
        if(other.startTime!==10||other.duration!==2||
           reversed.duration!==-3||early.startTime!==0||early.duration!==5||
           current.duration!==p.now()||current.startTime!==0)throw 2;
        const all=p.getEntries();
        if(all.length!==9||all[0]!==early||all[3]!==start||all[4]!==span||
           all[5]!==part||all[8]!==end)throw 3;
        all.length=0;
        if(p.getEntriesByType('measure').length!==6||
           p.getEntriesByName('load','measure')[0]!==span||
           p.getEntriesByName('load','mark')[0]!==first)throw 4;
        p.clearMeasures('load');
        p.clearMarks('ready');
        if(p.getEntriesByName('load').length!==2||
           p.getEntriesByName('ready').length!==0||p.getEntries().length!==7)throw 5;
        p.clearMarks();
        if(p.getEntries().length!==5)throw 6;
        p.clearMeasures();
        if(p.getEntries().length!==0)throw 7;
    "#,
    );
}

#[test]
fn clearing_resource_timings_preserves_marks_and_measures() {
    let mut p = page("", false);
    run(
        &mut p,
        r#"
        const p = performance;
        const start = p.mark("start"), elapsed = p.measure("elapsed", "start");
        if(p.clearResourceTimings()!==undefined || p.getEntriesByType("resource").length!==0 ||
           p.getEntriesByName("start")[0]!==start || p.getEntriesByName("elapsed")[0]!==elapsed)
            throw 1;
        try { p.clearResourceTimings.call({}); throw 2 }
        catch(e) { if(!(e instanceof TypeError)) throw e }
    "#,
    );
}

#[test]
fn invalid_measures_never_publish_an_entry() {
    let mut p = page("", false);
    run(
        &mut p,
        r#"
        const p=performance;
        function rejects(name,f){
            try{f()}catch(e){if(e.name===name)return;throw e}
            throw 1;
        }
        for(const f of [
            ()=>p.measure(),()=>p.measure.call({},'x'),()=>p.clearMeasures.call({}),
            ()=>p.measure('x',{duration:1}),()=>p.measure('x',{detail:0}),
            ()=>p.measure('x',{start:1,end:2,duration:1}),
            ()=>p.measure('x',{start:0},'end'),()=>p.measure('x',{start:-1}),
            ()=>p.measure('x',{end:Infinity}),()=>p.measure('x',{start:NaN}),
            ()=>p.measure('x',{end:5,duration:-1})
        ]) rejects('TypeError',f);
        rejects('SyntaxError',()=>p.measure('missing','unknown'));
        rejects('DataCloneError',()=>p.measure('bad',{start:1,detail:()=>1}));
        let order='';
        const m=p.measure('only',{
            get detail(){order+='d';return {n:5}},
            get duration(){order+='t'},
            get end(){order+='e';return 2},
            get start(){order+='s';return 0}
        });
        if(order!=='dtes'||m.detail.n!==5||m.duration!==2)throw 2;
        rejects('SyntaxError',()=>p.measure('next',{end:'only'}));
        if(p.getEntries().length!==1)throw 3;
        p.mark("again",{startTime:8});
        p.mark("again",{startTime:3});
        const later=p.measure("latest",{start:"again",end:10});
        if(later.startTime!==3||later.duration!==7)throw 4;
        Array.prototype.sort=()=>{throw 5};
        if(p.getEntries()[3].startTime!==8)throw 6;
    "#,
    );
}

#[test]
fn live_members_reuse_the_paid_walk_for_every_index() {
    let [short,long]=[4,2_000].map(|count|{
        let mut p=page(&format!("<main>{}</main>","<b name=row class=each></b>".repeat(count)),false);
        run(&mut p, r#"
            const m=document.querySelector("main");
            const lists=[m.children,m.childNodes,m.getElementsByClassName("each"),document.getElementsByName("row")];
            for(const list of lists)if(list[2]!==m.firstChild.nextSibling.nextSibling)throw 1;
        "#);
        slices(&mut p,r#"
            for(let i=0;i<60;i++) for(const list of lists)
                if(list[1]!==list.item(1)||!list.length)throw 2;
        "#,10_000)
    });
    assert!(long <= short + 2, "short {short}, long {long}");
}

#[test]
fn live_members_repeated_collection_requests_reuse_the_paid_walk() {
    let [short,long]=[4,128].map(|count|{
        let mut p=page(&format!("<!doctype html><main>{}</main>","<b name=row class=each></b>".repeat(count)),false);
        run(&mut p, r#"
            const m=document.querySelector("main");
            m.getElementsByClassName("each").length;
            document.getElementsByName("row").length;
        "#);
        slices(&mut p,r#"
            for(let i=0;i<20;i++) {
                m.setAttribute("title",i);
                if(m.getElementsByClassName("each")[1]!==document.getElementsByName("row").item(1))throw 1;
            }
        "#,10_000)
    });
    assert!(long <= short + 3, "short {short}, long {long}");
}
