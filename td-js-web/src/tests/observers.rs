// DOM §4.3. Delivery order, filters, transient registrations and old values.
use super::*;

#[test]
fn watched_chart_attributes_share_the_edit_summary() {
    use crate::dom::counted::CALLS;
    let mut p = page("<svg><circle id=point /></svg>", false);
    run(
        &mut p,
        r#"
        const point=document.getElementById("point");
        const a=new MutationObserver(()=>{}), b=new MutationObserver(()=>{});
        a.observe(document,{attributes:true,subtree:true});
        b.observe(point,{attributeOldValue:true});
        customElements.define("x-counter",class extends HTMLElement {});
        new DOMParser().parseFromString("<b></b>","text/html");
    "#,
    );
    CALLS.set(0);
    run(
        &mut p,
        r#"
        for(let i=0;i<64;i++)point.setAttribute("cx",i);
        const left=a.takeRecords(),right=b.takeRecords();
        if(left.length!==64||right.length!==64) throw 1;
        for(let i=0;i<64;i++){
            const r=left[i],s=right[i];
            if(r===s||r.target!==point||r.type!=="attributes"||r.attributeName!=="cx"||
               r.addedNodes.length||r.removedNodes.length||r.addedNodes===r.removedNodes||
               r.previousSibling!==null||s.nextSibling!==null||r.oldValue!==null||
               s.oldValue!==(i===0?null:String(i-1))) throw 2;
        }
    "#,
    );
    let calls = CALLS.get();
    println!("64 SVG writes with two observers used {calls} binding calls");
    assert!(calls < 450, "{calls}");
}

#[test]
fn custom_reactions_see_queued_changes_before_a_nested_edit() {
    let mut p = page("<x-tone id=t></x-tone>", false);
    run(
        &mut p,
        r#"
        const tone=document.getElementById("t"), records=[];
        const obs=new MutationObserver(()=>{throw 1});
        obs.observe(tone,{attributeOldValue:true});
        customElements.define("x-tone",class extends HTMLElement {
            static get observedAttributes(){return ["data-color"]}
            attributeChangedCallback(name,old,value) {
                const list=obs.takeRecords(), r=list[0];
                if(list.length!==1 || r.attributeName!==name || r.target!==this ||
                   r.oldValue!==old || r.addedNodes.length || r.removedNodes.length) return;
                records.push(value);
                if(value==="red")this.setAttribute(name,"blue");
            }
        });
        tone.setAttribute("DATA-COLOR","red");
        tone.removeAttribute("data-COLOR");
        if(records.length!==3||records[0]!=="red"||records[1]!=="blue"||
           records[2]!==null||obs.takeRecords().length) throw 2;
    "#,
    );
}

#[test]
fn observer_batches() {
    let mut p = page("<p id=x>start</p>", false);
    run(
        &mut p,
        r#"
        const e=document.getElementById('x');
        let log='';
        const obs=new MutationObserver(function(list,me){
            if(this!==obs || me!==obs || !(list[0] instanceof MutationRecord)) throw 1;
            for(const r of list)log+=r.type+':'+r.attributeName+':'+r.oldValue+',';
            if(log.startsWith('a')&&log.endsWith('start,'))e.className='final';
        });
        obs.observe(e,{attributeFilter:['class'],characterDataOldValue:true,subtree:true});
        obs.observe(document,{attributes:true,attributeOldValue:true,subtree:true,attributeFilter:['class']});
        queueMicrotask(()=>log+='a');
        e.setAttribute('title','ignored');
        e.className='x'; e.classList.add('y');
        e.firstChild.data='end';
        queueMicrotask(()=>log+='b');
        if(log!=='')throw 2;
    "#,
    );
    run(
        &mut p,
        r#"
        if(log!=='aattributes:class:null,attributes:class:x,characterData:null:start,battributes:class:x y,')throw log;
        if(obs.takeRecords().length)throw 2;
    "#,
    );
}

#[test]
fn observer_tree_edits() {
    let mut p = page("<p id=x>old</p><div id=y><b></b><i></i></div>", false);
    run(
        &mut p,
        r#"
        const e=document.getElementById('x'), y=document.getElementById('y');
        let n=0;
        const obs=new MutationObserver(list=>n+=list.length);
        obs.observe(document,{childList:true,subtree:true,characterData:true});
        e.textContent='new';
        let a=obs.takeRecords();
        if(a.length!==1 || a[0].type!=='childList'||a[0].target!==e || a[0].addedNodes[0]!==e.firstChild ||
           a[0].removedNodes.item(0).data!=='old' || a[0].nextSibling!==null)throw 1;
        const before=y.firstChild,after=y.lastChild;
        y.insertBefore(e,after);
        a=obs.takeRecords();
        if(a.length!==2 || a[0].removedNodes[0]!==e || a[1].previousSibling!==before ||
            a[1].nextSibling!==after || a[1].addedNodes[0]!==e)throw 2;
        y.replaceChildren('a','b');
        a=obs.takeRecords();
        if(a.length!==1 || a[0].addedNodes.length!==2 || a[0].removedNodes.length!==3)throw 3;
        e.firstChild.data='gone';
    "#,
    );
    run(
        &mut p,
        "if(n!==1)throw n;e.firstChild.data='later';if(obs.takeRecords().length)throw 4",
    );
}

#[test]
fn observer_disconnect_and_callback_errors() {
    let mut h = Clock::default();
    let mut s=load(r#"<p id=x>.</p><script>
        const e=document.getElementById('x');
        const one=new MutationObserver(()=>{throw 1});
        const two=new MutationObserver(list=>{e.textContent+=list.length;two.disconnect()});
        one.observe(e,{attributes:true});two.observe(e,{attributes:true});
        e.className='x';one.disconnect();one.observe(e,{attributes:true});
        two.observe(e,{attributeOldValue:true});
        e.className='y';
        const obs=new MutationObserver(()=>{throw 1});
        for(const o of [{},{attributes:false,attributeFilter:[]},{characterData:false,characterDataOldValue:true}]) {
          try{obs.observe(e,o);throw 2}catch(e){if(!(e instanceof TypeError))throw e}
        }
        Map.prototype.forEach=WeakRef.prototype.deref=()=>{throw 3};
    </script>"#,&mut h).unwrap().unwrap();
    assert_eq!(s.errors(), 1);
    assert_timer_text(&mut s, ".2");
}

#[test]
fn observer_order_and_options() {
    let mut p = page("<p id=x>.</p>", false);
    run(
        &mut p,
        r#"
        const e=document.getElementById('x');
        let log='',added,removed;
        const one=new MutationObserver(([r])=>{
            added=r.addedNodes;removed=r.removedNodes;log+='1';
        });
        const two=new MutationObserver(([r])=>{
            if(added===r.addedNodes||removed===r.removedNodes)throw 1;
            log+='2';
        });
        Object.prototype.childList=true;
        for(const options of [true,null,undefined,1,'x']){
            try{one.observe(e,options);throw 1}catch(err){if(!(err instanceof TypeError))throw err}
        }
        delete Object.prototype.childList;
        two.observe(e,{childList:true});
        one.observe(document,{childList:true,subtree:true});
        Array.prototype.sort=()=>{throw 3};
        e.textContent='ok';
    "#,
    );
    run(&mut p, "if(log!=='12')throw log");
}

#[test]
fn observer_unwatched_text_reuses_its_child() {
    let mut p = page("<p id=x>.</p><b id=y></b>", false);
    run(
        &mut p,
        r#"
        const e=document.getElementById('x');
        const obs=new MutationObserver(()=>{throw 1});
        obs.observe(document.getElementById('y'),{childList:true});
        e.textContent='a';
        obs.disconnect();
        e.textContent='b';
    "#,
    );
    assert_eq!(
        p.dom
            .tree
            .records()
            .filter(|r| !r.removed.is_empty())
            .count(),
        0
    );
}

#[test]
fn unrelated_edits_do_not_move_delivery_before_a_microtask() {
    let mut p = page("<i id=x></i>", false);
    run(
        &mut p,
        r#"
        const x=document.getElementById("x");
        let log="";
        new MutationObserver(()=>log+="b").observe(x,{attributeFilter:["class"]});
        x.setAttribute("title","ignore");
        queueMicrotask(()=>log+="a");
        x.className="observed";
    "#,
    );
    run(&mut p, "if(log!=='ab')throw log");
}

#[test]
fn observer_refs_survive_a_sweep_without_retaining_targets() {
    let mut p = page("<p id=x></p>", false);
    let initial = p.dom.tree.live_nodes();
    run(
        &mut p,
        r#"
        let count=0;
        const obs=new MutationObserver(list=>count+=list.length);
        let held=document.createElement('i');
        obs.observe(held,{attributes:true});
        function pressure(){
            for(let i=0;i<80;i++){
                let d=document.createElement('b');
                obs.observe(d,{attributes:true});
            }
        }
        pressure();
    "#,
    );
    run(&mut p, "held.className='alive';pressure()");
    run(&mut p, "pressure();held.className='after trim'");
    run(
        &mut p,
        "if(count!==2)throw count;obs.disconnect();held.className='ignored';held=null",
    );
    run(
        &mut p,
        "if(count!==2)throw count;for(let i=0;i<80;i++)document.createElement('u')",
    );
    assert_eq!(p.dom.tree.live_nodes(), initial);
}

#[test]
fn transient_registration_does_not_schedule_an_early_notification() {
    let mut p = page("<main id=m><i></i></main>", false);
    run(
        &mut p,
        r#"
        const m=document.getElementById('m'), item=m.firstChild;
        let log="";
        new MutationObserver(list=>log+=list.length).observe(m,{attributes:true,subtree:true});
        item.remove();
        queueMicrotask(()=>log+="a");
        item.className="transient";
    "#,
    );
    run(&mut p, "if(log!=='a1')throw log;item.className='after'");
    run(&mut p, "if(log!=='a1')throw log");
}

#[test]
fn unmatched_removals_expire_before_sweeping_detached_parents() {
    let mut p = page("<main id=m><i></i></main>", false);
    let initial = p.dom.tree.live_nodes();
    run(
        &mut p,
        r#"
        const m=document.getElementById("m"), first=m.firstChild;
        const second=document.createElement("i");
        let count=0;
        const opts={attributes:true,subtree:true};
        new MutationObserver(list=>count+=list.length).observe(m,opts);
        first.remove();
        const obs=new MutationObserver(list=>count+=list.length);
        function detach(){
            const parent=document.createElement('div');
            parent.append(second);
            obs.observe(parent,opts);
            second.remove();
        }
        detach();
    "#,
    );
    run(&mut p, "for(let i=0;i<80;i++)document.createElement('u')");
    assert_eq!(p.dom.tree.live_nodes(), initial + 1);
    run(
        &mut p,
        "obs.disconnect();first.className='a';second.className='b'",
    );
    run(&mut p, "if(count)throw count");
}
