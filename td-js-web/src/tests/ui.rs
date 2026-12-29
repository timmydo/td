use super::*;

#[test]
fn ui_constructors_and_brands() {
    let mut p = page("<button id=b>test</button>", false);
    run(
        &mut p,
        r#"
        const a=new UIEvent("x",{view:window,detail:5});
        const k=new KeyboardEvent("keyup",{key:"K",code:"KeyK",location:2,ctrlKey:true,repeat:true});
        const m=new MouseEvent("mouseover",{clientX:8,clientY:9,button:1,buttons:4,shiftKey:true});
        const q=new PointerEvent("pointerup",{pointerId:21,pointerType:"pen",pressure:.7,isPrimary:true});
        const w=new WheelEvent("wheel",{deltaX:4,deltaY:-1,deltaMode:WheelEvent.DOM_DELTA_LINE});
        const b=document.getElementById("b"),f=new FocusEvent("blur",{relatedTarget:b});
        if(!(a instanceof Event)||a.view!==window||a.detail!==5)throw 1;
        if(!(k instanceof UIEvent)||k.key!=="K"||k.code!=="KeyK"||k.location!==2||!k.repeat||!k.ctrlKey||k.altKey)throw 2;
        if(!(m instanceof UIEvent)||m.x!==8||m.y!==9||m.pageX!==8||m.button!==1||m.buttons!==4||!m.shiftKey)throw 3;
        if(!(q instanceof MouseEvent)||q.pointerId!==21||q.pointerType!=="pen"||q.pressure!==.7||!q.isPrimary)throw 4;
        if(!(w instanceof MouseEvent)||w.deltaX!==4||w.deltaY!==-1||w.deltaMode!==1||w.DOM_DELTA_PAGE!==2)throw 5;
        if(!(f instanceof UIEvent)||f.relatedTarget!==b||f.isTrusted)throw 6;
        for(const [type,prop,bad] of [[MouseEvent,"clientY",k],[PointerEvent,"pressure",m],
            [FocusEvent,"relatedTarget",m],[KeyboardEvent,"key",a],[UIEvent,"detail",new Event("x")]]){
            let denied=false;
            try{Object.getOwnPropertyDescriptor(type.prototype,prop).get.call(bad)}catch(e){denied=e instanceof TypeError}
            if(!denied)throw 7;
        }
        let observed=false;
        b.onpointerdown=e=>{observed=e instanceof PointerEvent && !e.isTrusted && e.clientX===7;return false};
        if(b.dispatchEvent(new PointerEvent("pointerdown",{cancelable:true,clientX:7,isTrusted:true}))||!observed)throw 8;
    "#,
    );
}

#[test]
fn ui_host_click_and_keys_resist_constructor_and_prototype_replacement() {
    let mut host = Clock::default();
    let mut s=load(r#"<button id=b>waiting</button><script>
       const b=document.getElementById("b");
       const Pointer=PointerEvent, Mouse=MouseEvent, Key=KeyboardEvent;
       let seen;
       b.onkeydown=e=>{
           if(!(e instanceof Key)||!e.isTrusted||e.key!=="K"||e.code!=="KeyK"||!e.repeat||e.location!==0)throw 1;
           b.textContent="key";
       };
       b.onclick=e=>{
           if(!(e instanceof Mouse)||!(e instanceof Pointer))throw 2;
           if(!seen) {
               if(!e.isTrusted||e.pointerType!=="mouse"||e.clientX!==0||e.relatedTarget!==null||e.altKey)throw 3;
               b.textContent+=" click";seen=e;
               const fake=new Pointer("click",{__proto__:null,isTrusted:true});
               if(fake===e||fake.isTrusted||!e.isTrusted)throw 4;
               queueMicrotask(()=>b.dispatchEvent(seen));
           }else if(!e.isTrusted){b.textContent+=" synthetic"}
           else throw 5;
       };
       Object.setPrototypeOf(Pointer,function(){return seen});
       window.PointerEvent=window.KeyboardEvent=null;
       Object.defineProperty(Object.prototype,"clientX",{get(){throw 6}});
       Object.prototype.altKey=true;
       Object.prototype.relatedTarget=b;
       Object.prototype.trusted=true;
       Object.prototype.ui={key:"bad"};
       Reflect.apply=null; WeakMap.prototype.get=null; Object.defineProperty=null;
    </script>"#,&mut host).unwrap().unwrap();
    let memory = Budget::new(4 << 20).unwrap();
    let b = by_id(&s.snapshot(&memory).unwrap(), "b");
    s.keyboard(&mut host, b, public_key(KeyKind::Down)).unwrap();
    s.click(&mut host, b).unwrap();
    assert_eq!(s.errors(), 0);
    assert_eq!(
        first(&s.snapshot(&memory).unwrap(), b),
        "key click synthetic"
    );
}

#[test]
fn ui_interest_matches_each_listener_kind_and_handler_removal() {
    let mut p = page("<span></span>", false);
    for &kind in &[
        UiKind::KeyDown,
        UiKind::KeyUp,
        UiKind::Click,
        UiKind::MouseDown,
        UiKind::MouseUp,
        UiKind::MouseOver,
        UiKind::MouseOut,
        UiKind::MouseEnter,
        UiKind::MouseLeave,
        UiKind::MouseMove,
        UiKind::PointerDown,
        UiKind::PointerUp,
        UiKind::PointerMove,
        UiKind::PointerOver,
        UiKind::PointerOut,
        UiKind::PointerEnter,
        UiKind::PointerLeave,
        UiKind::PointerCancel,
        UiKind::Wheel,
        UiKind::Scroll,
        UiKind::Focus,
        UiKind::Blur,
        UiKind::FocusIn,
        UiKind::FocusOut,
    ] {
        let name = kind.name();
        run(&mut p, &format!("document.on{name}=()=>{{}};"));
        assert_eq!(
            p.dom.ui,
            UiInterest::from_mask(f64::from(1_u32 << (kind as u8))).unwrap(),
            "{name}"
        );
        run(&mut p, &format!("document.on{name}=null;"));
        assert_eq!(p.dom.ui, UiInterest::default());
    }
    for mask in [0.5, -1., f64::NAN, 16777216.] {
        assert!(UiInterest::from_mask(mask).is_err());
    }
}

#[test]
fn ui_interest_tracks_capture_once_replacement_and_sweep() {
    let mut p = page("<button id=b></button>", false);
    run(
        &mut p,
        r#"
        const b=document.getElementById("b"),f=()=>{};
        new EventTarget().addEventListener("wheel",f);
        b.onwheel={};
        window.addEventListener("mousemove",f);
        window.addEventListener("mousemove",f);
        window.addEventListener("mousemove",f,true);
        window.removeEventListener("mousemove",f);
        b.addEventListener("mouseup",f,{once:true});
        b.onpointermove=f;
        b.onpointermove=()=>{};
        b.onpointermove=null;
    "#,
    );
    assert!(p.dom.ui.has(UiKind::MouseMove));
    assert!(p.dom.ui.has(UiKind::MouseUp));
    assert!(!p.dom.ui.has(UiKind::PointerMove));
    assert!(!p.dom.ui.has(UiKind::Wheel));
    run(
        &mut p,
        r#"
        window.removeEventListener("mousemove",f,true);
        b.dispatchEvent(new MouseEvent("mouseup"));
        b.onwheel=f;
    "#,
    );
    assert!(!p.dom.ui.has(UiKind::MouseMove));
    assert!(!p.dom.ui.has(UiKind::MouseUp));
    assert!(p.dom.ui.has(UiKind::Wheel));
    run(
        &mut p,
        r#"
        b.onwheel={};
        function discard() {
            const n=document.createElement("i");
            n.onpointerover=()=>n;
        }
        const held=document.createElement("b");
        held.onpointerdown=f;
        discard();
        for(let i=0;i<128;i++)document.createElement("div");
    "#,
    );
    assert!(p.dom.ui.has(UiKind::PointerDown));
    assert!(!p.dom.ui.has(UiKind::PointerOver));
    run(&mut p, "held.onpointerdown=null;");
    assert_eq!(p.dom.ui, UiInterest::default());
}

#[test]
fn ui_hosts_check_targets_and_keep_activation_separate() {
    let mut host = Clock::default();
    let mut s=load(r#"<button id=b>wait</button><input type=password id=p><script>
        const b=document.getElementById("b"),p=document.getElementById("p");
        window.onkeydown=window.onkeyup=window.onclick=()=>{throw 1};
        window.onfocus=window.onblur=window.onmouseenter=()=>{throw 2};
        document.addEventListener("focus",e=>{
            if(!(e instanceof FocusEvent)||e.target!==b||!e.isTrusted||e.bubbles||e.cancelable||e.relatedTarget!==null)throw 3;
            b.textContent="f";
        },true);
        window.onfocusin=e=>{if(e.target!==b||!e.composed)throw 4;b.textContent+="i"};
        b.onmouseenter=e=>{
            if(!(e instanceof MouseEvent)||e.composed||e.bubbles||e.cancelable)throw 5;
            b.textContent+="m";
        };
        window.onscroll=e=>{
            if(e.target!==document||!e.bubbles||e.cancelable||!e.isTrusted)throw 6;
            b.textContent+="s";
        };
        b.onblur=e=>{if(e.target!==b||e.bubbles)throw 7;b.textContent+="b"};
        window.onfocusout=e=>{if(e.target!==b||!e.bubbles)throw 8;b.textContent+="o";p.remove()};
        p.onmousemove=()=>{throw 9};
    </script>"#,&mut host).unwrap().unwrap();
    let memory = Budget::new(4 << 20).unwrap();
    let doc = s.snapshot(&memory).unwrap();
    let b = by_id(&doc, "b");
    let p = by_id(&doc, "p");
    for key in [KeyKind::Down, KeyKind::Up] {
        assert!(!s.keyboard(&mut host, p, public_key(key)).unwrap());
    }
    use UiKind::*;
    for (id, kind) in [
        (b, Click),
        (b, KeyDown),
        (b, KeyUp),
        (doc.root(), Focus),
        (p, Focus),
        (p, FocusIn),
        (b, Focus),
        (b, FocusIn),
        (b, MouseEnter),
        (b, Scroll),
        (doc.root(), Scroll),
        (b, Blur),
        (b, FocusOut),
        (p, MouseMove),
    ] {
        assert!(!s.ui_event(&mut host, id, kind, UiEvent::default()).unwrap());
    }
    assert_eq!(s.errors(), 0);
    assert_eq!(first(&s.snapshot(&memory).unwrap(), b), "fimsbo");
}
