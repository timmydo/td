use super::*;

#[test]
fn element_style_follows_attribute_edits_and_selector_state() {
    let mut p = page(
        "<main style='color:red; bad: x; FONT-SIZE:12px'></main>",
        false,
    );
    run(
        &mut p,
        r#"
        const m=document.querySelector('main'), s=m.style;
        if(!(s instanceof CSSStyleDeclaration) || s!==m.style || s.parentRule!==null) throw 1;
        if(s.cssText!=='color: red; font-size: 12px;' || s.length!==2 || s[0]!=='color' ||
           s.item(1)!=='font-size' || s.item(-1)!=='' || s[2]!==undefined || !(0 in s)) throw 2;
        if(s.color!=='red' || s.fontSize!=='12px' || s['font-size']!==s.fontSize ||
           !('backgroundColor' in s) || Object.keys(s)+''!=='0,1') throw 3;
        if(m.getAttribute('style')!=='color:red; bad: x; FONT-SIZE:12px') throw 4;
        s.color='blue';
        s.marginTop='1em';
        s['background-color']='red';
        if(m.getAttribute('style')!=='color: blue; font-size: 12px; margin-top: 1em; background-color: red;')throw 5;
        m.setAttribute("STYLE","display:none");
        if(s.color!=='' || s.display!=='none' || s[0]!=='display' || s.length!==1)throw 6;
        m.removeAttribute("style");
        if(s.length!==0 || m.matches("[style]"))throw 7;
        m.style='opacity: 0.5; z-index: 2';
        if(s.opacity!=='0.5'||s.zIndex!=='2'||!m.matches("[style]"))throw 8;
        s.cssFloat="left";
        if(s.float!=="left" || s.cssFloat!=="left")throw 9;
        s.gridGap='3px';
        if(s.gap!=='3px' || s.getPropertyValue("GRID-GAP")!=="3px")throw 10;
        s.cssText=null;
        if(m.getAttribute("style")!==""||s.length!==0)throw 11;
    "#,
    );
    assert!(p.dirty());
}

#[test]
fn style_mutations_notify_once_per_successful_edit() {
    let mut p = page("<p style='color:red'></p>", false);
    run(
        &mut p,
        r#"
        const el=document.querySelector("p"), s=el.style, records=[];
        const obs=new MutationObserver(list=>records.push(...list));
        obs.observe(el,{attributes:true,attributeOldValue:true,attributeFilter:["style"]});
        s.setProperty("color","red");
        s.setProperty("color","blue","normal");
        s.setProperty("width","10px!important");
        s.setProperty("--x","foo; color:green");
        s.setProperty("unsupported","0");
        s.width="oops";
        if(s.removeProperty("width")!=="" || obs.takeRecords().length!==0)throw 1;
        if(s.setProperty("COLOR","blue","ImPORTant")!==undefined) throw 2;
        if(s.getPropertyPriority("Color")!=="important" || s.getPropertyValue("COLOR")!=="blue") throw 3;
        s.color="blue";
        if(s.getPropertyPriority("color")!=="" || s.removeProperty("CoLoR")!=="blue") throw 4;
        if(el.getAttribute("style")!=="") throw 5;
        s.setProperty("--X","var(--accent, red)");
        s.setProperty("--x","blue");
        if(s.getPropertyValue("--X")!=="var(--accent, red)" || s.getPropertyValue("--x")!=="blue")throw 6;
        s.setProperty("--x",null,"invalid");
        if(s.cssText!=="--X: var(--accent, red);") throw 7;
    "#,
    );
    run(
        &mut p,
        r#"
        if(records.length!==6 || records[0].target!==el || records[0].attributeName!=="style" ||
           records[0].oldValue!=="color:red" || records[1].oldValue!=="color: blue !important;" ||
           records[2].oldValue!=="color: blue;" || records[3].oldValue!=="")throw 1;
    "#,
    );
}

#[test]
fn style_conversion_happens_before_reading_the_current_attribute() {
    let mut p = page("<input type=password nonce=hidden value=private>", false);
    run(
        &mut p,
        r#"
        const el=document.querySelector("input"), s=el.style, log=[];
        for(const f of [()=>new CSSStyleDeclaration(),()=>s.item(),()=>s.setProperty("a"),
            ()=>s.getPropertyValue.call({},"color"),()=>s.width=Symbol()]){
            try{f();throw 1}catch(e){if(!(e instanceof TypeError))throw e}
        }
        String.prototype.toLowerCase=()=>{throw 1};
        WeakMap.prototype.get=()=>{throw 2};
        s.setProperty({toString(){log.push(1);return "height"}},
            {toString(){log.push(2);return "3px"}},
            {toString(){log.push(3);el.setAttribute("style","width: 2px");return "IMPORTANT"}});
        if(log+""!=="1,2,3" || s.cssText!=="width: 2px; height: 3px !important;") throw 3;
        s.backgroundImage="url(pic.png)";
        if(el.outerHTML!=='<input type="password" style="width: 2px; height: 3px !important; background-image: url(pic.png);">')throw 4;
    "#,
    );
}

#[test]
fn style_tracks_detached_owner_through_reclamation() {
    let mut p = page("<main></main>", false);
    let count = p.dom.tree.live_nodes();
    run(
        &mut p,
        r#"
        const m=document.querySelector("main");
        let held;
        function turn(){
            for(let i=0;i<96;i++){
                let el=document.createElement("p");
                el.style.display="block";m.append(el);
                if(!held)held=el.style;
                el.remove();
            }
        }
        turn();
    "#,
    );
    assert_eq!(p.dom.tree.live_nodes(), count + 1);
    run(
        &mut p,
        r#"
        if(held.display!=="block")throw 1;
        held.display="none";
        if(held.cssText!=="display: none;")throw 2;
        turn();held=null;
    "#,
    );
    assert_eq!(p.dom.tree.live_nodes(), count);
}

#[test]
fn style_rejections_do_not_change_attributes_or_publish_records() {
    let budget = Budget::new(32 << 20).unwrap();
    let limits = ParseLimits {
        attribute_bytes: 16,
        ..ParseLimits::default()
    };
    let (doc, _) = parse_with_options(
        "<p style='color:red'>",
        limits,
        &budget,
        ParseOptions { scripting: true },
    );
    let mut p = Page::new(
        doc.unwrap(),
        limits,
        EngineOptions {
            hash_key: [13, 14],
            stress: false,
            verify: true,
            print: false,
        },
        &mut Clock::default(),
    )
    .unwrap();
    run(
        &mut p,
        r#"
        const el=document.querySelector("p"), s=el.style;
        const observer=new MutationObserver(()=>{throw 1});
        observer.observe(el,{attributes:true});
        for(const fn of [()=>s.backgroundColor="blue",()=>s.cssText="color:red;width:0",()=>s.setProperty("--x","(".repeat(33)),
            ()=>s.setProperty("--x","t".repeat(16385))]){
            try{fn();throw 2}catch(e){if(!(e instanceof RangeError))throw e}
        }
        s.setProperty("--"+"x".repeat(16385),"large");
        s.setProperty("unsupported","(".repeat(33));
        if(s.cssText!=="color: red;" || el.getAttribute("style")!=="color:red" || observer.takeRecords().length) throw 3;
    "#,
    );
    assert!(!p.dirty());
}
