use super::*;

#[test]
fn custom_events_keep_the_path_through_listener_edits() {
    let mut p = page("<main><button>publish</button></main>", false);
    run(
        &mut p,
        r#"
        const box=document.querySelector("main"), button=box.firstChild;
        const detail={title:"issue"}, e=new CustomEvent("publish",{detail,bubbles:true,cancelable:true});
        if(!(e instanceof Event) || e.isTrusted || e.target || e.currentTarget || e.detail!==detail) throw 1;
        let steps="",path;
        window.addEventListener("publish",event=>{
            if(event.eventPhase!==Event.CAPTURING_PHASE)throw 2;
            path=event.composedPath();
            if(path[0]!==button || path[1]!==box || path[4]!==document || path[5]!==window)throw 3;
            path.length=0;
            button.remove();
            steps+="A";
        },true);
        button.addEventListener("publish",event=>{
            if(event.eventPhase!==Event.AT_TARGET || event.target!==button || event.currentTarget!==button)throw 4;
            if((!steps.includes("B") && event.composedPath()[1]!==box) || button.isConnected)throw 5;
            let refused=false;
            try{box.dispatchEvent(event)}catch(error){refused=error.name==="InvalidStateError" && error instanceof Error && !(error instanceof TypeError)}
            if(!refused)throw 6;
            steps+="B";
        });
        box.addEventListener("publish",event=>{
            if(event!==e || e.detail.title!=="issue" || event.eventPhase!==Event.BUBBLING_PHASE)throw 7;
            event.preventDefault();
            steps+="C";
        });
        window.addEventListener("publish",()=>steps+="D");
        if(button.dispatchEvent(e)!==false || steps!=="ABCD" || !e.defaultPrevented)throw 8;
        if(e.composedPath().length!==0 || e.target!==button || e.currentTarget || e.eventPhase!==Event.NONE)throw 9;
        if(button.dispatchEvent(e)!==false || steps!=="ABCDB")throw 10;
    "#,
    );
    assert_eq!(p.listener_errors(), 0);
}

#[test]
fn synthetic_dispatch_and_standalone_targets() {
    let mut p = page("<section><p></p></section>", false);
    run(
        &mut p,
        r#"
        const bus=new EventTarget(), signal=new Event("update",{cancelable:true});
        const item=document.querySelector("p");
        let log="";
        document.addEventListener("update",()=>log+="D",true);
        document.addEventListener("update",()=>log+="X");
        bus.addEventListener("update",e=>{
            log+="A";
            e.preventDefault();
            e.stopImmediatePropagation();
        },{passive:true,once:true});
        bus.addEventListener("update",()=>{log+="B"});
        item.addEventListener("update",()=>log+="P");
        if(!bus.dispatchEvent(signal) || log!=="A" || signal.defaultPrevented)throw 1;
        if(!bus.dispatchEvent(signal) || log!=="AB")throw 2;
        if(!item.dispatchEvent(signal) || log!=="ABDP")throw 3;
        window.addEventListener("only",event=>{
            if(event.composedPath().length!==1 || event.target!==window)throw 4;
            log+="W";
        });
        if(!dispatchEvent(new Event("only")) || log!=="ABDPW")throw 5;
        function refuses(f) {
            let rejected=false;
            try{f()}catch(error){rejected=error instanceof TypeError}
            if(!rejected)throw 6;
        }
        refuses(()=>new Event());
        refuses(()=>new CustomEvent());
        refuses(()=>new Event("x",1));
        refuses(()=>bus.dispatchEvent(Object.create(Event.prototype)));
        refuses(()=>EventTarget.prototype.dispatchEvent.call(item.classList,signal));
        refuses(()=>Event.prototype.preventDefault.call({}));
        Object.prototype[1]={bubbles:true,detail:"inherited"};
        const custom=new CustomEvent("detail");
        delete Object.prototype[1];
        if(custom.detail!==null || custom.composed || custom.cancelable || custom.bubbles)throw 7;
        refuses(()=>Object.getOwnPropertyDescriptor(CustomEvent.prototype,"detail").get.call(signal));
    "#,
    );
    assert_eq!(p.listener_errors(), 0);
}

#[test]
fn nested_signals_drive_a_queue_from_a_real_click() {
    let mut p = page(
        "<button id=b>add</button><ol id=q><li>one</li></ol><output id=o></output>",
        false,
    );
    run(
        &mut p,
        r#"
        const b=document.getElementById("b"), q=document.getElementById("q"), out=document.getElementById("o");
        let seen=null;
        q.addEventListener("added",e=>{
            if(!q.contains(e.target) || e.isTrusted)throw 1;
            out.textContent=e.detail.name+":"+q.childElementCount;
            e.preventDefault();
        });
        b.addEventListener("click",e=>{
            if(!(e instanceof NativeEvent) || !e.isTrusted)throw 2;
            seen=e;
            const row=document.createElement("li"), name="new";
            row.append(name);
            q.prepend(row," ");
            if(!row.dispatchEvent(new CustomEvent("added",{detail:{name},bubbles:true,cancelable:true})))
                e.preventDefault();
            else throw 3;
        });
        const NativeEvent=Event; window.Event=null;
        Object.prototype.composed=true;
        Reflect.apply=null;
        WeakMap.prototype.get=null;
        Object.defineProperty=null;
    "#,
    );
    let b = by_id(p.document(), "b");
    let mut h = Clock::default();
    let task = p.click(&mut h, b, 1).unwrap();
    assert_eq!(finish(&mut p, &mut h, task), Outcome::Normal);
    assert!(p.default_prevented());
    assert_eq!(first(p.document(), by_id(p.document(), "o")), "new:2");
    run(
        &mut p,
        r#"
        if(!seen.isTrusted || seen.target!==b || seen.currentTarget)throw 1;
        if(q.dispatchEvent(seen)!==false || seen.isTrusted || seen.target!==q)throw 2;
    "#,
    );
    assert_eq!(p.listener_errors(), 0);
}

#[test]
fn variadic_placement_and_membership() {
    let mut p = page(
        "<!doctype html><main id=m><i>A</i><i>B</i><i>C</i></main>",
        false,
    );
    run(
        &mut p,
        r#"
        const m=document.getElementById("m"),a=m.firstChild,b=a.nextSibling,c=b.nextSibling;
        if(!document.isConnected || !document.contains(b) || !a.contains(a) || b.contains(null))throw 1;
        m.append(); m.prepend();
        if(m.childElementCount!==3 || m.textContent!=="ABC")throw 2;
        let refused=false;
        try{m.append(a,"!",{toString(){throw 10}})}catch(e){refused=e===10}
        if(!refused || m.textContent!=="ABC")throw 3;
        m.prepend(c,a,"-");
        if(m.textContent!=="CA-B")throw 4;
        m.append(c,"+",c);
        if(m.textContent!=="A-B+C" || m.childElementCount!==3)throw 5;
        a.nextSibling.remove();
        b.remove(); b.remove();
        if(m.contains(b) || b.isConnected || !b.contains(b.firstChild) || m.childElementCount!==2)throw 6;
        m.remove();
        if(a.isConnected || !m.contains(c) || m.textContent!=="A+C")throw 7;
        document.firstChild.remove();
        if(document.firstChild!==document.body.parentNode)throw 8;
        document.body.append(m);
        if(!c.isConnected || !document.contains(m))throw 9;
    "#,
    );
}

#[test]
fn custom_event_construction_ignores_a_replaced_superclass() {
    let mut p = page("", false);
    run(
        &mut p,
        r#"
        const original=new CustomEvent("ready",{detail:1}), plain=new Event("plain");
        let chosen=original;
        Object.setPrototypeOf(CustomEvent,function(){return chosen});
        const next=new CustomEvent("update",{detail:2});
        if(next===original || next.type!=="update" || next.detail!==2 || original.detail!==1)throw 1;
        chosen=plain;
        const third=new CustomEvent("third");
        if(!(third instanceof Event) || !(third instanceof CustomEvent) || third===plain)throw 2;
        let refused=false;
        try { Object.getOwnPropertyDescriptor(CustomEvent.prototype,"detail").get.call(plain) }
        catch(e){refused=e instanceof TypeError}
        if(!refused)throw 3;
        refused=false;
        try{new CustomEvent(Symbol())}catch(e){refused=e instanceof TypeError}
        if(!refused)throw 4;
        class Derived extends CustomEvent {}
        if(new Derived("sub",{detail:7}).detail!==7)throw 5;
    "#,
    );
}

#[test]
fn detached_paths_and_document_load_do_not_reach_the_window() {
    let mut p = page("<main><p></p></main>", false);
    run(
        &mut p,
        r#"
        const box=document.querySelector("main"), item=box.firstChild;
        let log="";
        window.addEventListener("load",()=>log+="W",true);
        document.addEventListener("load",()=>log+="D",true);
        item.dispatchEvent(new Event("load",{bubbles:true}));
        document.dispatchEvent(new Event("load",{bubbles:true}));
        if(log!=="DD") throw 1;
        window.dispatchEvent(new Event("load"));
        if(log!=="DDW")throw 2;
        box.remove();
        window.addEventListener("signal",()=>log+="X",true);
        document.addEventListener("signal",()=>log+="X");
        box.addEventListener("signal",e=>{
            const path=e.composedPath();
            if(path.length!==2 || path[0]!==item || path[1]!==box)throw 3;
            log+="A";
        },true);
        item.addEventListener("signal",()=>log+="B");
        box.addEventListener("signal",()=>log+="C");
        item.dispatchEvent(new Event("signal",{bubbles:true}));
        if(log!=="DDWABC")throw 4;
    "#,
    );
    assert_eq!(p.listener_errors(), 0);
}

#[test]
fn global_event_target_and_interface_objects() {
    let mut p = page("", false);
    run(
        &mut p,
        r#"
        const bus=new EventTarget(), log=[];
        if(!(window instanceof EventTarget) || window.dispatchEvent!==EventTarget.prototype.dispatchEvent)throw 1;
        for(const name of ["EventTarget","Event","CustomEvent"]) {
            const d=Object.getOwnPropertyDescriptor(window,name);
            if(!d || d.enumerable || !d.configurable || !d.writable)throw 2;
        }
        function note(e) {log.push(e.target===bus?"B":e.target===window?"W":"?")}
        addEventListener("done",note);
        window.addEventListener.call(bus,"done",note);
        window.dispatchEvent.call(bus,new Event("done"));
        dispatchEvent(new Event("done"));
        window.removeEventListener.call(bus,"done",note);
        bus.dispatchEvent(new Event("done"));
        if(log.join("")!=="BW")throw 3;
    "#,
    );
}
