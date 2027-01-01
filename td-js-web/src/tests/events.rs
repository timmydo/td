use super::*;

#[test]
fn reported_errors_reach_the_window_and_support_legacy_cancellation() {
    let mut p = page("<body></body>", false);
    run(
        &mut p,
        r#"
        let seen,order="";
        const problem=new TypeError("optional feature");
        window.addEventListener("error",event=>{
            seen=event;
            if(event.error!==problem || event.target!==window || event.currentTarget!==window ||
               !(event instanceof ErrorEvent) || !(event instanceof Event) ||
               !event.isTrusted || !event.cancelable ||event.bubbles||event.composed)throw 1;
            order+="l";
        },{once:true});
        document.body.onerror=function(message,file,line,column,value){
            if(this!==window||arguments.length!==5||message!==seen.message||
               file!==""||line!==0||column!==0||value!==problem)throw 2;
            order+="h";
            return true;
        };
        const report=reportError;
        if(report(problem)!==undefined||!seen.defaultPrevented||seen.currentTarget!==null||
            !seen.message.includes("optional feature")||order!=="lh")throw 3;
        window.onerror=null;
        try{throw problem}catch(e){reportError(e)}
        for(const f of [()=>report(),()=>report.call(document,problem),()=>new report(problem)]) {
            try{f();throw 4}catch(e){if(!(e instanceof TypeError))throw e}
        }
    "#,
    );
    assert_eq!(p.listener_errors(), 1);
}

#[test]
fn error_events_keep_the_payload_and_ordinary_resource_errors_use_one_argument() {
    let mut p = page("<body></body>", false);
    run(
        &mut p,
        r#"
        const problem={},e=new ErrorEvent("error",{message:7,error:problem,filename:"x\ud800",lineno:-1,colno:4.8,cancelable:true});
        if(e.isTrusted||e.message!=="7"||e.filename!=="x\ufffd"||e.lineno!==4294967295||
           e.colno!==4||e.error!==problem||new ErrorEvent("x").error!==null)throw 1;
        let count=0;
        window.onerror=function(message,file,line,col,error){
            if(arguments.length===5&&message==="7"&&error===problem)count++;
            if(arguments.length===1&&message.type==="error")count++;
            return false;
        };
        if(!window.dispatchEvent(e)||window.dispatchEvent(new Event("error",{cancelable:true}))||count!==2)throw 2;
        try{Object.getOwnPropertyDescriptor(ErrorEvent.prototype,"error").get.call(new Event("x"));throw 3}
        catch(error){if(!(error instanceof TypeError))throw error}
        try{new ErrorEvent();throw 4}catch(error){if(!(error instanceof TypeError))throw error}
    "#,
    );
    assert_eq!(p.listener_errors(), 0);
}

#[test]
fn nested_reports_are_counted_without_recursing_or_losing_later_reports() {
    let mut p = page("", false);
    run(
        &mut p,
        r#"
        const hostile={toString(){reportError("conversion");throw 1}};
        let calls=0;
        window.addEventListener("error",e=>{
            calls++;
            if(calls===1) {
                if(!e.message||e.error!==hostile)throw 2;
                reportError("listener");
            } else if(e.error!==undefined)throw 3;
            e.preventDefault();
        });
        reportError(hostile);
        reportError(undefined);
        if(calls!==2)throw 4;
    "#,
    );
    assert_eq!(p.listener_errors(), 2);
}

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

#[test]
fn deferred_document_load_targets_and_checkpoints() {
    let mut h = Clock::default();
    let mut page = load(
        r#"
        <p id=x></p>
        <script>
        const out=document.getElementById("x");
        if(document.readyState!=="interactive" || document.onreadystatechange!==null ||
            window.onload!==null || document.body.onload!==null)throw 1;
        document.addEventListener("DOMContentLoaded",e=>{
            if(document.readyState!=="interactive" || !e.isTrusted || e.target!==document || !e.bubbles)throw 2;
            out.textContent+="D";
            Promise.resolve().then(()=>{if(document.readyState==="interactive")out.textContent+="d"});
        });
        document.onreadystatechange=function(e){
            if(document.readyState!=="complete" || this!==document || e.target!==document ||
               e.currentTarget!==this || !e.isTrusted || e.bubbles || e.cancelable || e.composed)throw 3;
            out.textContent+="R";
            queueMicrotask(()=>out.textContent+="r");
        };
        document.addEventListener("load",()=>out.textContent+="!",true);
        window.addEventListener("load",e=>out.textContent+="W");
        document.body.onload=function(e){
            if(document.readyState!=="complete" || this!==window || e.target!==document ||
               e.currentTarget!==window || e.type!=="load" || !e.isTrusted || e.bubbles ||
               e.cancelable || e.composed || e.eventPhase!==Event.AT_TARGET ||
               e.composedPath().length!==1 || e.composedPath()[0]!==window)throw 4;
            out.textContent+="L";
            queueMicrotask(()=>out.textContent+="l");
        };
        if(window.onload!==document.body.onload)throw 5;
        </script>
        <script>out.textContent+=document.readyState;</script>
    "#,
        &mut h,
    ).unwrap().unwrap();
    assert_eq!(page.errors(), 0);
    assert_timer_text(&mut page, "interactiveDdRrWLl");
}

#[test]
fn handler_properties_track_listener_order_and_cancellation() {
    let mut p = page("<button onclick='throw 1'></button>", false);
    run(
        &mut p,
        r#"
        const b=document.querySelector("button");
        if(b.onclick!==null || b.oninput!==null || window.onclick!==null)throw 1;
        let log="";
        function callback(e){if(this!==b || e.target!==b)throw 2;log+="H";return false}
        b.addEventListener("click",()=>log+="A");
        b.onclick=()=>log+="!";
        b.addEventListener("click",()=>log+="B");
        b.onclick=callback;
        b.addEventListener("click",callback);
        const click=()=>b.dispatchEvent(new Event("click",{bubbles:true,cancelable:true}));
        document.onclick=e=>log+=e.defaultPrevented?"D":"d";
        window.onclick=()=>log+="W";
        if(click() || log!=="AHBHDW" || b.onclick!==callback)throw 3;
        b.removeEventListener("click",callback);
        log="";
        if(click() || log!=="AHBDW")throw 4;
        b.onclick=null;
        b.onclick=callback;
        log="";
        if(click() || log!=="ABHDW")throw 5;
        b.onclick="throw 1";
        log="";
        if(!click() || log!=="ABdW" || b.onclick!==null)throw 6;
        b.addEventListener("input",()=>b.oninput=callback);
        b.oninput=()=>log+="!";
        if(!b.dispatchEvent(new Event("input")) || log!=="ABdWH")throw 7;
        const obj={handleEvent(){throw 8}};
        b.onchange=obj;
        if(b.onchange!==obj || !b.dispatchEvent(new Event("change")))throw 8;
        const d=Object.getOwnPropertyDescriptor(window,"onclick");
        try{d.get.call(new EventTarget());throw 8}catch(e){if(!(e instanceof TypeError))throw e}
    "#,
    );
    assert_eq!(p.listener_errors(), 0);
}

#[test]
fn property_return_false_cancels_a_host_click() {
    let mut h = Clock::default();
    let mut page = load(
        r#"
        <button id=x></button><script>
            const b=document.getElementById("x");
            b.onclick=e=>{b.textContent+=e.isTrusted?"T":"F";b.onclick=null;return false};
            document.onclick=e=>{b.textContent+=e.defaultPrevented?"P":"N"};
        </script>"#,
        &mut h,
    )
    .unwrap()
    .unwrap();
    let budget = Budget::new(4 << 20).unwrap();
    let id = by_id(&page.snapshot(&budget).unwrap(), "x");
    assert!(page.click(&mut h, id).unwrap());
    assert!(!page.click(&mut h, id).unwrap());
    assert_timer_text(&mut page, "TPN");
    assert_eq!(page.errors(), 0);
}

#[test]
fn handler_removal_during_dispatch_and_detached_cycles() {
    let mut p = page("<section></section>", false);
    let baseline = p.dom.tree.live_nodes();
    run(
        &mut p,
        r#"
        const section=document.querySelector("section");
        let count=0;
        section.addEventListener("click",()=>{
            section.onclick=null;
            section.onclick=()=>count++;
        },{once:true});
        section.onclick=()=>count++;
        section.dispatchEvent(new Event("click"));
        if(count!==0)throw 1;
        section.dispatchEvent(new Event("click"));
        if(count!==1)throw 2;
        let retained;
        function build(keep) {
            for(let i=0;i<128;i++) {
                const b=document.createElement("button");
                b.onclick=()=>b;
                if(keep && i===7)retained=b.onclick;
            }
        }
        build(true);
    "#,
    );
    assert_eq!(p.dom.tree.live_nodes(), baseline + 1);
    run(
        &mut p,
        r#"
        if(retained().onclick!==retained || retained().isConnected)throw 1;
        retained=null;
        build(false);
    "#,
    );
    assert_eq!(p.dom.tree.live_nodes(), baseline);
    assert_eq!(p.listener_errors(), 0);
}

#[test]
fn programmatic_load_has_no_legacy_target_override_or_completion() {
    let mut p = page("<body></body>", false);
    run(
        &mut p,
        r#"
        let count=0;
        onload=function(e) {
            if(this===window && e.target===window && !e.isTrusted)count++;
        };
        window.dispatchEvent(new Event("load"));
        document.dispatchEvent(new Event("readystatechange"));
        window.dispatchEvent(new Event("windowLoad"));
        if(count!==1 || document.readyState!=="interactive")throw 1;
        document.body.onload=null;
        if(window.onload!==null)throw 2;
        document.body.innerHTML="<button onclick='throw 3'>test</button>";
        if(document.body.firstChild.onclick!==null)throw 4;
    "#,
    );
    assert_eq!(p.listener_errors(), 0);
}

#[test]
fn body_frameset_and_unbound_window_handlers() {
    let mut p = page("<body></body>", false);
    run(
        &mut p,
        r#"
        const body=document.body, frameset=document.createElement("frameset");
        body.innerHTML="<svg><frameset></frameset></svg>";
        const foreign=body.firstChild.firstChild;
        if(foreign.tagName!=="frameset")throw 1;
        for(const name of ["onload","onerror"]) {
            const {get,set}=Object.getOwnPropertyDescriptor(window,name);
            const first=()=>1, second=()=>2;
            set(first);
            if(get.call(null)!==first || body[name]!==first || frameset[name]!==first)throw 2;
            foreign[name]=second;
            if(foreign[name]!==second || get()!==first)throw 3;
            frameset[name]=second;
            if(window[name]!==second || body[name]!==second)throw 4;
            body[name]=null;
            if(get()!==null || frameset[name]!==null)throw 5;
            try{set.call({},first);throw 6}catch(e){if(!(e instanceof TypeError))throw e}
        }
    "#,
    );
}
