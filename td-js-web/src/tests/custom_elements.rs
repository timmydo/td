use super::*;

#[test]
fn custom_elements_upgrade_and_react_to_live_tree_edits() {
    let mut p = page("<x-count id=old data-n=1></x-count>", false);
    run(
        &mut p,
        r#"
        let log="", resolved=false;
        const old=document.getElementById("old");
        class Counter extends HTMLElement {
            static get observedAttributes(){return ["data-n"];}
            constructor(){super();log+="new ";}
            connectedCallback(){log+="+ ";}
            disconnectedCallback(){log+="- ";}
            attributeChangedCallback(name,was,now,ns){
                if(name!=="data-n" || ns!==null)throw 1;
                log+=was+":"+now+" ";
            }
        }
        const wait=customElements.whenDefined("x-count");
        wait.then(c=>resolved=c===Counter);
        customElements.define("x-count",Counter);
        if(!(old instanceof Counter) || customElements.get("x-count")!==Counter ||
           customElements.getName(Counter)!=="x-count" || old!==document.querySelector("x-count") ||
           log!=="new null:1 + ")throw 1;
    "#,
    );
    run(
        &mut p,
        r#"
        if(!resolved)throw 2;
        old.dataset.n="2";old.removeAttribute("data-n");old.remove();
        if(log!=="new null:1 + 1:2 2:null - ")throw 3;
        log="";
        const c=document.createElement("X-COUNT"), direct=new Counter();
        if(!(c instanceof Counter) || direct.localName!=="x-count")throw 4;
        document.body.appendChild(c);
        const box=document.createElement("div");
        box.appendChild(direct);
        document.body.appendChild(box);
        box.remove();
        if(log!=="new new + + - ")throw 5;
    "#,
    );
    assert_eq!(p.listener_errors(), 0);
}

#[test]
fn custom_elements_upgrade_detached_subtrees_and_isolate_failures() {
    let mut p = page("<body>", false);
    run(
        &mut p,
        r#"
        const parent=document.createElement("div");
        parent.innerHTML="<x-tag></x-tag>";
        const child=parent.firstChild;
        class Tag extends HTMLElement {
            connectedCallback(){this.textContent="ok"}
        }
        customElements.define("x-tag",Tag);
        if(child instanceof Tag)throw 1;
        customElements.upgrade(parent);
        if(!(child instanceof Tag) || child.textContent!=="")throw 2;
        document.body.appendChild(parent);
        if(child.textContent!=="ok")throw 3;
        for(const [name,c] of [["x-tag",Tag],["x-next",Tag],["X-B",class {}],
            ["x-t",()=>{}],["foo",class {}],["font-face",class {}]]) {
            let bad=false;
            try{customElements.define(name,c)}catch(e){bad=true}
            if(!bad)throw 4;
        }
        class Bad extends HTMLElement {connectedCallback(){throw 5}}
        customElements.define("x-bad",Bad);
        parent.innerHTML="<x-bad></x-bad><x-tag></x-tag>";
        if(parent.lastChild.textContent!=="ok")throw 6;
    "#,
    );
    assert_eq!(p.listener_errors(), 1);
}

#[test]
fn nested_reactions_preserve_order_and_move_between_parents() {
    let mut p = page("<div><x-item></x-item></div>", false);
    run(
        &mut p,
        r#"
        let log="";
        class Item extends HTMLElement {
            connectedCallback(){log+="+"}
            disconnectedCallback(){log+="-"}
        }
        customElements.define("x-item",Item);
        const child=document.querySelector("x-item");
        document.body.replaceChildren(child);
        if(log!=="+-+")throw 1;
        class Parent extends HTMLElement {connectedCallback(){this.firstChild.remove()}}
        customElements.define("x-parent",Parent);
        const parent=new Parent();
        parent.appendChild(new Item());
        document.body.appendChild(parent);
        if(log!=="+-++-")throw 2;
    "#,
    );
    assert_eq!(p.listener_errors(), 0);
}

#[test]
fn detached_parsing_failed_construction_and_definition_jobs() {
    let mut p = page("<x-job></x-job>", false);
    run(
        &mut p,
        r#"
        let jobs="";
        customElements.whenDefined("x-job").then(()=>jobs+="defined ");
        customElements.define("x-job", class extends HTMLElement {
            connectedCallback(){queueMicrotask(()=>jobs+="connected ")}
        });
        const box=document.createElement("div");
        box.innerHTML="<x-job></x-job>";
        if(!(box.firstChild instanceof customElements.get("x-job")))throw 1;
        class Broken extends HTMLElement {constructor(){super();this.partial=true;throw 2}}
        class Edited extends HTMLElement {constructor(){super();this.id="bad"}}
        customElements.define("x-broken",Broken);
        customElements.define("x-edited",Edited);
        const broken=document.createElement("x-broken"), edited=document.createElement("x-edited");
        if(broken instanceof Broken || broken.partial || edited.id || edited instanceof Edited)throw 3;
    "#,
    );
    run(&mut p, r#"if(jobs!=="defined connected ")throw 4"#);
    assert_eq!(p.listener_errors(), 2);
}

#[test]
fn construction_and_then_getters_can_detach_upgrade_candidates() {
    let mut p = page("<x-first></x-first><x-second></x-second>", false);
    run(
        &mut p,
        r#"
        const one=document.querySelector("x-first"), two=document.querySelector("x-second");
        let connected=0;
        class First extends HTMLElement {
            constructor(){super();this.remove()}
            connectedCallback(){connected++}
        }
        class Second extends HTMLElement {
            static get then(){two.remove()}
        }
        customElements.whenDefined("x-second");
        customElements.define("x-second",Second);
        if(two.isConnected || !(two instanceof Second))throw 1;
        customElements.define("x-first",First);
        if(one.isConnected || connected!==1)throw 2;
        document.body.append(one);
        if(connected!==2)throw 3;
    "#,
    );
    assert_eq!(p.listener_errors(), 0);
}
