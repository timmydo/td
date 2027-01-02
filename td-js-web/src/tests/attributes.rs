use super::*;

#[test]
fn only_new_connected_script_sources_get_one_failure_task() {
    use crate::script::Step;

    let mut host = Clock::default();
    let mut session = load(
        r#"<p id=x>start</p><script id=parser>
            const x=document.getElementById("x");
            const a=document.createElement("SCRIPT"), b=document.createElement("script");
            if(!(a instanceof HTMLScriptElement) || !a.async || a.src!=="" || a.type!=="")throw 1;
            a.async=false;
            a.type="module";
            a.src="/a";
            a.integrity="abc";
            if(a.async || a.hasAttribute("async") || a.getAttribute("src")!=="/a" ||
               a.getAttribute("type")!=="module" || a.getAttribute("integrity")!=="abc")throw 2;
            a.onerror=e=>{if(e.target===a && !e.bubbles && e.isTrusted)x.textContent+="a"};
            b.addEventListener("error",()=>x.textContent+="b");
            const section=document.createElement("div");
            section.append(a);
            document.body.append(b);
            b.setAttribute("src","/b");
            document.body.append(section);
            document.head.append(a);
            b.src="/again";
            const data=document.createElement("script");
            data.type="application/json";
            data.src="/data";
            document.body.append(data);
            const parsed=document.getElementById("parser");
            parsed.src="/parser";
            document.body.append(parsed);
            clearTimeout(1);
            x.textContent="end";
        </script>"#,
        &mut host,
    )
    .unwrap()
    .unwrap();
    assert_timer_text(&mut session, "end");
    assert_eq!(host.steps.iter().filter(|s| **s == Step::Added).count(), 2);
    assert!(session.run_due_timer(&mut host).unwrap());
    assert!(session.run_due_timer(&mut host).unwrap());
    assert_timer_text(&mut session, "endba");
    assert_eq!(session.next_timer_ms(), None);
    assert_eq!(session.errors(), 0);
}

#[test]
fn script_loading_attributes_reflect_nullable_and_boolean_values() {
    let mut p = page("", false);
    run(
        &mut p,
        r#"
        const s=document.createElement('script');
        if(s.defer || s.crossOrigin!==null)throw 1;
        s.defer=true;
        if(!s.defer || s.getAttribute("defer")!=="")throw 2;
        s.defer=false;
        if(s.hasAttribute("defer"))throw 3;
        for(const value of ["", "anonymous", "invalid"]) {
            s.crossOrigin=value;
            if(s.crossOrigin!=="anonymous" || s.getAttribute("crossorigin")!==value)throw 4;
        }
        for(const missing of [null,undefined]) {
            s.crossOrigin="USE-CREDENTIALS";
            if(s.crossOrigin!=="use-credentials")throw 5;
            s.crossOrigin=missing;
            if(s.crossOrigin!==null || s.hasAttribute("crossorigin"))throw 6;
        }
    "#,
    );
}

#[test]
fn live_attributes() {
    let mut p = page(
        "<p id=x class=old data-here=yes></p><input id=i type=password value=private><input id=j value=ok>",
        false,
    );
    run(
        &mut p,
        r#"
        const e=document.getElementById("x");
        if(!e.hasAttribute("DaTa-HeRe") || e.getAttribute("new")!==null)throw 1;
        e.setAttribute("CLASS","new");
        if(!e.classList.contains("new") || !e.matches("[data-here=yes].new"))throw 2;
        const log=[];
        e.setAttribute({toString(){log.push(1);return "data-A"}},{toString(){log.push(2);return "b"}});
        if(log+""!=="1,2" || document.querySelector("[data-a=b]")!==e)throw 3;
        if(!e.toggleAttribute("hidden") || !e.toggleAttribute("hidden",true)
           || e.getAttribute("HIDDEN")!=="" || e.toggleAttribute("hidden",false))throw 4;
        e.removeAttribute("class");e.removeAttribute("class");
        if(e.className!=="" || e.getAttributeNames()+""!=="id,data-here,data-a")throw 5;
        for (const args of [[],["bad name","value"],["a=b",1],["",1]]) {
            try{e.setAttribute(...args);throw 6}catch(err){
                if(!(args.length?err instanceof DOMException && err.name==="InvalidCharacterError":err instanceof TypeError))throw err;
            }
        }
        if(document.getElementById("j").getAttribute("value")!=="ok")throw 10;
        const input=document.getElementById("i");
        if(input.hasAttribute("value")||input.getAttribute("value")!==null
           ||input.getAttributeNames().includes("value"))throw 7;
        try{input.setAttribute("type","text");throw 8}catch(err){if(!(err instanceof TypeError))throw err}
        if(input.getAttribute("type")!=="password")throw 9;
    "#,
    );
}

#[test]
fn dataset_round_trip() {
    let mut p = page(
        "<p id=x data-foo-bar=a data--long=2 data-__proto__=item></p>",
        false,
    );
    run(
        &mut p,
        r#"
        const e=document.getElementById('x'),d=e.dataset;
        if(e.dataset!==d || d.fooBar!=="a" || d.Long!=="2" || d.__proto__!=="item")throw 1;
        if(Object.keys(d)+""!=="fooBar,Long,__proto__")throw 2;
        d.someURL=42;
        if(e.getAttribute("data-some-u-r-l")!=="42" || !("someURL" in d))throw 3;
        e.removeAttribute('data-foo-bar');
        if("fooBar" in d || d.fooBar!==undefined)throw 4;
        delete d.Long;
        if(e.hasAttribute('data--long'))throw 5;
        try {d['wrong-name']=1;throw 6}catch(e){if(!(e instanceof DOMException && e.name==="SyntaxError"))throw e}
        const sym=Symbol(); d[sym]=5;
        if(d[sym]!==5 || Reflect.preventExtensions(d) || Reflect.ownKeys(d).at(-1)!==sym)throw 7;
        d.toString=null;
        if(d.toString!=='null' || d['some-u-r-l']!==undefined)throw 8;
        Object.defineProperty(d,"x",{value:12,configurable:true});
        if(d.x!=="12" || !Object.hasOwn(d,"x"))throw 9;
    "#,
    );
}

#[test]
fn retained_dataset_after_detach() {
    let mut p = page("<p id=x data-name=visible></p>", true);
    run(
        &mut p,
        "let d; {let e=document.getElementById('x'); d=e.dataset; e.remove()}",
    );
    run(
        &mut p,
        r#"
        if(d.name!=="visible")throw 1;
        Object.defineProperty(Array.prototype,"0",{set(){throw 3}});
        String.prototype.charCodeAt=String.fromCharCode=Reflect.ownKeys=()=>{throw 2};
        d.nextName=4;
        if(Object.keys(d)+""!=="name,nextName" || d.nextName!=="4")throw 4
    "#,
    );
}

#[test]
fn attribute_limits_and_descriptors() {
    let budget = Budget::new(32 << 20).unwrap();
    let limits = ParseLimits {
        name_bytes: 16,
        attribute_bytes: 9,
        ..ParseLimits::default()
    };
    let (doc, _) = parse_with_options(
        "<p id=x title=ok></p>",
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
        const e=document.getElementById('x'), d=e.dataset;
        const name='data-'+'ü'.repeat(6);
        e.removeAttribute(name);
        if(e.hasAttribute(name)||e.getAttribute(name)!==null)throw 1;
        for(const call of [()=>e.setAttribute(name,1),()=>e.toggleAttribute(name),
                            ()=>e.id='ü'.repeat(5),()=>d.key='x'.repeat(2000)]){
          try{call();throw 2}catch(err){if(!(err instanceof RangeError))throw err}
        }
        if(e.id!=='x'||d.key!==undefined||!e.toggleAttribute('title',true)||e.getAttribute('title')!=='ok')throw 3;
        for(const call of [()=>e.removeAttribute('href'),()=>e.toggleAttribute('href'),
            ()=>e.getAttribute(),()=>e.hasAttribute(),()=>e.removeAttribute(),()=>e.toggleAttribute(),
            ()=>new DOMStringMap()]){
          try{call();throw 4}catch(err){if(!(err instanceof TypeError))throw err}
        }
        try{d['a b']=1;throw 4}catch(e){if(!(e instanceof DOMException && e.name==="InvalidCharacterError"))throw e}
        if(Reflect.defineProperty(d,'x',{get(){return 4}}) ||
           Reflect.defineProperty(d,'x',{value:1,configurable:false}))throw 5;
        if(Reflect.defineProperty(d,'x',{}) || !Reflect.defineProperty(d,'x',{writable:true})
           || d.x!=='undefined')throw 7;
        if(!Reflect.defineProperty(d,'x',{value:42,enumerable:false,writable:false,configurable:true})
           || d.x!=='42' || !Object.getOwnPropertyDescriptor(d,'x').enumerable)throw 6;
    "#,
    );
}

#[test]
fn a_popover_attribute_does_not_mean_the_popover_is_showing() {
    let mut p = page("<article><div id=menu popover open></div></article>", false);
    run(
        &mut p,
        r#"
        const menu=document.getElementById("menu");
        if(menu.matches(":popover-open")||menu.closest(":popover-open")!==null)throw 1;
        if(document.querySelector("article:has(:popover-open)")!==null)throw 2;
        if(document.querySelectorAll(":popover-open, [popover]:not(:popover-open)").length!==1)throw 3;
        if(menu.matches(":is(:popover-open)")||!menu.matches(":not(:POPOVER-OPEN)"))throw 4;
        try{document.querySelector(":popover-open()");throw 5}catch(e){if(e.name!=="SyntaxError")throw e}
    "#,
    );
}

#[test]
fn svg_attribute_case_and_namespaces() {
    let mut p = page(
        "<svg id=x viewBox='0 0 1 1' xlink:href='url' xml:lang=en nonce=private><input id=y value=public /></svg>",
        false,
    );
    run(
        &mut p,
        r#"
        const e=document.getElementById('x');
        if(document.getElementById('y').getAttribute('value')!=='public')throw 4;
        if(e.getAttribute('viewBox')!=='0 0 1 1'||e.hasAttribute('viewbox'))throw 1;
        if(e.getAttributeNames()+''!=='id,viewBox'||e.hasAttribute('nonce')||e.hasAttribute('xlink:href'))throw 2;
        e.setAttribute('data-Large','x');
        if(e.getAttribute('data-Large')!=='x'||Object.keys(e.dataset).length)throw 3;
    "#,
    );
}

#[test]
fn chart_presentation_is_writable_only_with_the_svg_spelling() {
    let mut p = page("<svg id=chart></svg><math id=m></math>", false);
    run(
        &mut p,
        r#"
        const ns="http://www.w3.org/2000/svg", svg=document.getElementById("chart");
        const attrs=(el,entries)=>{
            for (const [name,value] of Object.entries(entries)){
                el.setAttribute(name,value);
                if(el.getAttribute(name)!==value)throw name;
                el.removeAttribute(name);
                if(el.hasAttribute(name))throw name;
            }
        };
        attrs(svg,{focusable:"false",version:"1.1",xmlns:ns,display:"block",overflow:"hidden",tabindex:"-1"});
        attrs(document.createElementNS(ns,"text"),{"text-anchor":"middle","text-align":"center",
            "transform-origin":"12 24",visibility:"visible",dx:"2",dy:"3"});
        attrs(document.createElementNS(ns,"circle"),{"vector-effect":"non-scaling-stroke"});
        attrs(document.createElementNS(ns,"g"),{"clip-rule":"evenodd","clip-path":"url(#box)",filter:"url(#shadow)"});
        attrs(document.createElementNS(ns,"clipPath"),{clipPathUnits:"userSpaceOnUse"});
        attrs(document.createElementNS(ns,"filter"),{filterUnits:"userSpaceOnUse"});
        attrs(document.createElementNS(ns,"feDropShadow"),{stdDeviation:"3","flood-color":"blue","flood-opacity":"0.3"});
        for(const [el,name] of [[svg,"onload"],[svg,"onclick"],[svg,"href"],[svg,"xlink:href"],
            [svg,"src"],[svg,"vectorEffect"],[document.getElementById("m"),"vector-effect"],
            [svg,"clippathunits"],[svg,"filterunits"],[svg,"stddeviation"],[document.getElementById("m"),"display"]]){
            try{el.setAttribute(name,"no");throw name}catch(e){if(!(e instanceof TypeError))throw e}
            if(el.hasAttribute(name))throw name;
        }
    "#,
    );
}

#[test]
fn parsed_svg_default_namespace_follows_qualified_attribute_edits() {
    let mut p = page(
        "<svg id=x xmlns='http://www.w3.org/2000/svg' xmlns:xlink='http://www.w3.org/1999/xlink'></svg>",
        false,
    );
    run(
        &mut p,
        r#"
        const svg=document.getElementById("x"), ns="http://www.w3.org/2000/svg";
        const attrs=svg.attributes;
        if(svg.getAttribute("xmlns")!==ns || svg.getAttributeNames()+""!=="id,xmlns" ||
            !svg.hasAttribute("xmlns") || attrs.length!==2 || attrs.item(1).value!==ns)throw 1;
        if(svg.hasAttribute("xlink") || svg.hasAttribute("xmlns:xlink"))throw 2;
        const changes=new MutationObserver(()=>{});
        changes.observe(svg,{attributes:true,attributeOldValue:true});
        svg.setAttribute("xmlns","other");
        if(attrs.getNamedItem("xmlns").value!=="other" || svg.getAttribute("xmlns")!=="other")throw 3;
        if(svg.toggleAttribute("xmlns") || svg.hasAttribute("xmlns") || attrs.length!==1)throw 4;
        if(!svg.toggleAttribute("xmlns") || svg.getAttribute("xmlns")!=="")throw 5;
        svg.removeAttribute("xmlns");
        if(attrs.getNamedItem("xmlns")!==null || svg.getAttribute("xmlns")!==null)throw 6;
        const edits=changes.takeRecords();
        if(edits.length!==4 || edits[0].attributeName!=="xmlns" || edits[0].oldValue!==ns ||
            edits[1].oldValue!=="other" || edits[2].oldValue!==null || edits[3].oldValue!=="")throw 7;
        svg.setAttribute("xmlns",ns);
        if(!svg.hasAttribute("xmlns") || attrs.item(1).value!==ns)throw 8;
    "#,
    );
}

#[test]
fn reflected_html_and_aria_attributes_are_live_and_use_the_mutation_path() {
    let mut p = page(
        "<div title='old' hidden=UNTIL-FOUND lang=en dir=RTL></div><svg></svg>",
        false,
    );
    run(
        &mut p,
        r#"
        const x=document.querySelector('div');
        if (x.title!=='old'||x.lang!=='en'||x.dir!=='rtl'||x.hidden!=='until-found') throw 1;
        const mo=new MutationObserver(()=>{});
        mo.observe(x,{attributes:true});
        x.hidden=false;
        x.title=42;
        x.lang='fr';
        x.dir='weird';
        x.ariaLabel='Read';
        x.role='button';
        if(x.hasAttribute('hidden')||x.dir!==''||x.lang!=='fr'||
           x.getAttribute('title')!=='42'||x.ariaLabel!=='Read'||x.getAttribute('role')!=='button')throw 2;
        if(mo.takeRecords().map(r=>r.attributeName).join()!=='hidden,title,lang,dir,aria-label,role')throw 3;
        x.setAttribute('aria-label','Open');
        if(x.ariaLabel!=='Open')throw 4;
        x.ariaLabel=null;
        if(x.ariaLabel!==null||x.hasAttribute('aria-label'))throw 5;
        x.hidden='uNTiL-FouNd';
        if(x.getAttribute('hidden')!=='until-found')throw 6;
        x.hidden={toString(){return 'UNTIL-FOUND'}};
        if(x.hidden!=='until-found')throw 9;
        x.hidden=undefined;
        if(x.hidden!==false)throw 10;
        try {x.hidden=Symbol();throw 11} catch(e) {if(!(e instanceof TypeError))throw e}
        x.hidden='false';
        if(x.hidden!==true||x.getAttribute('hidden')!=='')throw 7;
        try {Object.getOwnPropertyDescriptor(HTMLElement.prototype,'lang').get.call(document.querySelector('svg'));throw 8}
        catch(e){if(!(e instanceof TypeError)) throw e}
    "#,
    );
}

#[test]
fn rejected_adjacent_text_does_not_keep_unpublished_nodes() {
    let mut p = page("<p></p>", true);
    let initial = p.dom.tree.live_nodes();
    run(
        &mut p,
        r#"
        for(let i=0;i<20;i++) {
            try {
                document.documentElement.insertAdjacentText(i%2 ? "afterend" : "beforebegin","bad");
                throw 1;
            }
            catch(e) {if(!(e instanceof DOMException && e.name==="HierarchyRequestError"))throw e}
        }
    "#,
    );
    assert_eq!(p.dom.tree.live_nodes(), initial);
}

#[test]
fn adjacent_insertions_keep_identity_and_use_literal_text() {
    let mut p = page("<div><span>x</span>z</div>", true);
    run(
        &mut p,
        r#"
        const box=document.querySelector('div'), x=box.firstChild;
        const y=document.createElement('em');
        if(y.insertAdjacentElement('afterend',x)!==null||x.parentNode!==box)throw 1;
        y.insertAdjacentText('beforeend','<y>');
        if(x.insertAdjacentElement('AFTEREND',y)!==y || x.nextSibling!==y || y.childElementCount!==0)throw 2;
        x.insertAdjacentText('beforebegin','before');
        x.insertAdjacentText('afterbegin','left');
        x.insertAdjacentText('beforeend','right');
        if(box.textContent!=='beforeleftxright<y>z')throw 3;
        try{x.insertAdjacentElement('beforeend',box);throw 4}catch(e){if(!(e instanceof DOMException && e.name==="HierarchyRequestError"))throw e}
        try{x.insertAdjacentText('bad','fail');throw 5}catch(e){if(!(e instanceof DOMException && e.name==="SyntaxError"))throw e}
        try{x.insertAdjacentElement('afterbegin',box.lastChild);throw 6}catch(e){if(!(e instanceof TypeError))throw e}
        if(x.insertAdjacentElement('beforebegin',y)!==y || x.previousSibling!==y)throw 7;
    "#,
    );
}

#[test]
fn open_reflects_only_on_html_details() {
    let mut p = page(
        "<details open><summary>Show</summary></details><dialog></dialog>",
        false,
    );
    run(
        &mut p,
        r#"
        const d=document.querySelector("details"),other=document.querySelector("dialog");
        if(!(d instanceof HTMLDetailsElement) || !d.open)throw 1;
        d.open=0;
        if(d.hasAttribute("open"))throw 2;
        d.setAttribute("OPEN","value");
        if(!d.open)throw 3;
        d.toggleAttribute("open");
        if(d.open)throw 4;
        d.open=true;
        if(d.getAttribute("open")!=="")throw 5;
        const property=Object.getOwnPropertyDescriptor(HTMLDetailsElement.prototype,"open");
        for(const call of [()=>property.get.call(other),()=>property.set.call(other,true),
                ()=>other.setAttribute("open",""),()=>other.toggleAttribute("open")]){
            try{call();throw 6}catch(e){if(!(e instanceof TypeError))throw e}
        }
    "#,
    );
}

#[test]
fn inert_html_attributes_and_unknown_names_round_trip_without_running_code() {
    let mut p = page("<button id=b>start</button><input id=i>", false);
    run(
        &mut p,
        r#"
        const b=document.getElementById("b"), input=document.getElementById("i");
        b.setAttribute("type","button");
        b.setAttribute("name","action");
        if(b.type!=="button" || b.name!=="action") throw 1;
        input.setAttribute("name","search");
        if(input.name!=="search")throw 2;
        for(const name of ["unexpected","inert","popover","part","slot","itemprop","vendor:key"]) {
            b.setAttribute(name.toUpperCase(),42);
            if(b.getAttribute(name)!=="42" || b.toggleAttribute(name))throw 3;
            if(!b.toggleAttribute(name)) throw 4;
            b.removeAttribute(name);
            if(b.hasAttribute(name))throw 5;
        }
        b.setAttribute("onClick","this.textContent='ran'");
        if(b.getAttribute("onclick")!=="this.textContent='ran'" || b.onclick!==null)throw 6;
        b.dispatchEvent(new Event("click"));
        if(b.textContent!=="start")throw 7;
    "#,
    );
}

#[test]
fn inert_html_properties_reflect_through_the_observed_attributes() {
    let mut p = page("<label for=a></label><img alt=picture><input>", false);
    run(
        &mut p,
        r#"
        const l=document.querySelector('label'), i=document.querySelector('img');
        const field=document.querySelector('input');
        if(l.htmlFor!=="a" || i.alt!=="picture" || field.alt!=="")throw 1;
        const o=new MutationObserver(()=>{});
        o.observe(document.body,{attributes:true,subtree:true});
        l.htmlFor="field"; field.id="field"; i.alt=123; field.alt="send";
        if(l.getAttribute("for")!=="field" || document.getElementById("field")!==field ||
           i.getAttribute("alt")!=="123" || field.getAttribute("alt")!=="send")throw 2;
        if(o.takeRecords().map(r=>r.attributeName)+""!=="for,id,alt,alt")throw 3;
        l.removeAttribute("for"); i.removeAttribute("alt");
        if(l.htmlFor!=="" || i.alt!=="")throw 4;
        for(const [o,k,other] of [[HTMLLabelElement,"htmlFor",i],[HTMLImageElement,"alt",l]]) {
            const d=Object.getOwnPropertyDescriptor(o.prototype,k);
            try { d.set.call(other,"wrong"); throw 5 } catch(e) {if(!(e instanceof TypeError))throw e;}
        }
    "#,
    );
}

#[test]
fn inert_tab_index_tracks_the_attribute_and_focusable_defaults() {
    let mut p = page(
        "<div tabindex='-2'></div><a href='/x'></a><button></button><input type=hidden>",
        false,
    );
    run(
        &mut p,
        r#"
        const x=document.querySelector("div"), a=document.querySelector("a");
        if(x.tabIndex!==-2 || a.tabIndex!==0 || document.querySelector("input").tabIndex!==-1 ||
           document.querySelector("button").tabIndex!==0)throw 1;
        x.tabIndex=4.75;
        if(x.getAttribute("tabindex")!=="4")throw 2;
        x.setAttribute("tabindex","  +12 trailing");
        if(x.tabIndex!==12)throw 3;
        x.setAttribute("tabindex","wrong");
        if(x.tabIndex!==-1)throw 4;
        for(const c of ["\u00a0","\v","\ufeff"]) {
            x.setAttribute("tabindex"," "+c+"5");
            if(x.tabIndex!==-1)throw 6;
        }
        a.removeAttribute("tabindex");
        a.tabIndex=-1;
        if(a.tabIndex!==-1)throw 5;
    "#,
    );
}

#[test]
fn html_tag_interfaces_follow_the_namespace_on_each_wrapper_path() {
    let mut p = page(
        "<select><option>one</option></select><textarea></textarea><svg></svg>",
        false,
    );
    run(
        &mut p,
        r#"
        for (const [name,type] of [
            ["select",HTMLSelectElement],["textarea",HTMLTextAreaElement],
            ["option",HTMLOptionElement],["div",HTMLDivElement],["body",HTMLBodyElement],
            ["dialog",HTMLDialogElement],["link",HTMLLinkElement],["meta",HTMLMetaElement],
            ["ol",HTMLOListElement],["style",HTMLStyleElement],["span",HTMLSpanElement],
            ["head",HTMLHeadElement],["html",HTMLHtmlElement]
        ]) {
            const node=document.createElement(name.toUpperCase());
            if(!(node instanceof type)||!(node instanceof HTMLElement)||
               !(node.cloneNode() instanceof type)||node.constructor!==type)throw name;
            try{new type();throw 1}catch(e){if(!(e instanceof TypeError))throw e}
            const parsed=document.querySelector(name);
            if(parsed && !(parsed instanceof type))throw 2;
        }
        const svg=document.createElementNS("http://www.w3.org/2000/svg","style");
        if(svg instanceof HTMLStyleElement||!(svg instanceof SVGElement))throw 3;
        const Selected=HTMLSelectElement;
        window.HTMLSelectElement=function(){};
        if(!(document.createElement("select") instanceof Selected))throw 4;
        if(!((document.createElement("constructor")) instanceof HTMLElement))throw 5;
        if("value" in document.querySelector("textarea"))throw 6;
    "#,
    );
}

#[test]
fn metadata_reflects_observed_edits_and_keeps_policy_attributes_fixed() {
    let mut p = page(
        r#"<meta http-equiv=refresh content=1><meta charset=utf-8><meta name=Referrer content=origin><meta name=viewport content="width=device-width">"#,
        false,
    );
    run(
        &mut p,
        r#"
        const meta=document.createElement("meta");
        const obs=new MutationObserver(()=>{});
        obs.observe(meta,{attributes:true});
        meta.name="route-name";
        meta.setAttribute("data-transient","");
        document.head.append(meta);
        meta.content="main";
        const records=obs.takeRecords();
        if(meta.getAttribute("name")!=="route-name"||meta.content!=="main"||
           records.length!==3||records[2].attributeName!=="content")throw 1;
        meta.setAttribute("CONTENT","next");
        if(document.head.querySelector('meta[name="route-name"]').content!=="next")throw 2;
        function denied(f){try{f();throw 3}catch(e){if(!(e instanceof TypeError))throw e}}
        for(const node of document.querySelectorAll('meta')) {
            if(node===meta)continue;
            denied(()=>node.name="route");
            denied(()=>node.content="changed");
            denied(()=>node.removeAttribute("name"));
            denied(()=>node.toggleAttribute("content"));
        }
        if(document.querySelector("meta").httpEquiv!=="refresh"||meta.httpEquiv!==""||
           "domain" in document)throw 5;
        denied(()=>Object.getOwnPropertyDescriptor(HTMLMetaElement.prototype,"httpEquiv").get.call(document.body));
        denied(()=>meta.name=" ReFeRrEr ");
        denied(()=>meta.setAttribute("name","viewport"));
        denied(()=>meta.setAttribute("http-equiv","refresh"));
        denied(()=>Object.getOwnPropertyDescriptor(HTMLMetaElement.prototype,"content").get.call(document.body));
        if(meta.name!=="route-name")throw 4;
    "#,
    );
}

#[test]
fn inert_storage_keeps_navigation_fetches_and_private_fields_fixed() {
    let mut p = page(
        "<input type=password value=hidden autocomplete=current-password>",
        false,
    );
    run(
        &mut p,
        r#"
        const password=document.querySelector("input");
        for(const [tag,name] of [
            ["input","type"],["input","autocomplete"],["input","value"],["input","name"],
            ["input","inputmode"],["textarea","inputmode"],
            ["input","form"],["input","formaction"],["button","formtarget"],
            ["area","href"],["base","target"],["a","ping"],["base","href"],["source","src"],
            ["link","imagesrcset"],["link","rel"],["meta","http-equiv"],["form","action"],
            ["iframe","srcdoc"],["script","nonce"],["div","xlink:href"]
        ]){
            const e=tag==="input"?password:document.createElement(tag);
            for(const attempt of [()=>e.setAttribute(name,"changed"),()=>e.removeAttribute(name),
                                  ()=>e.toggleAttribute(name)]){
                try{attempt();throw name;}catch(err){if(!(err instanceof TypeError))throw err}
            }
        }
        if(password.getAttribute("type")!=="password" || password.getAttribute("value")!==null ||
           password.getAttribute("autocomplete")!=="current-password" || password.value!=="") throw 1;
    "#,
    );
}

#[test]
fn live_members_named_attributes_hide_nonces_and_private_values() {
    let mut p = page(
        "<input id=x nonce=hidden type=password value=secret title=visible>",
        false,
    );
    run(
        &mut p,
        r#"
        const el=document.querySelector("input"),attrs=el.attributes;
        if(attrs!==el.attributes||!(attrs instanceof NamedNodeMap)||attrs.length!==3||
            attrs[0].name!=="id"||attrs.item(1).value!=="password"||
            attrs.getNamedItem("TITLE")!==attrs.title||attrs.title.value!=="visible")throw 1;
        if(attrs.value||attrs.nonce||attrs.getNamedItem("value")!==null||attrs.item(3)!==null)throw 2;
        const title=attrs.title;
        el.title="updated";
        if(title.value!=="updated"||title.ownerElement!==el||title!==attrs.title)throw 3;
        title.value="edited";
        if(el.title!=="edited")throw 4;
        el.removeAttribute("title");
        el.setAttribute("extra","ok");
        if(attrs.title||attrs.length!==3||[...attrs][2].value!=="ok")throw 5;
        el.setAttribute("length","reserved");
        if(attrs.length!==4||attrs.getNamedItem("length").value!=="reserved")throw 6;
    "#,
    );
}

#[test]
fn live_review_attr_detaches_and_checks_alias_receivers() {
    let mut p = page("<b title=old></b>", false);
    run(
        &mut p,
        r#"
        const b=document.querySelector("b"),a=b.attributes.title;
        b.removeAttribute("TITLE");
        b.title="new";
        if(a.ownerElement!==null||b.attributes.title===a)throw 1;
        const next=b.attributes.title;
        b.toggleAttribute("title",false);
        b.title="again";
        if(next.ownerElement!==null||b.attributes.title===next)throw 2;
    "#,
    );
}

#[test]
fn live_review_attr_aliases_reject_wrong_receiver() {
    let mut p = page("<b></b>", false);
    run(
        &mut p,
        r#"
        for(const k of ["nodeValue","textContent"]){
            const d=Object.getOwnPropertyDescriptor(Attr.prototype,k);
            for(const f of [d.get,d.set]){
                try{f.call({},"x");throw 1}catch(e){if(!(e instanceof TypeError))throw e}
            }
        }
    "#,
    );
}

#[test]
fn live_members_token_replacement_and_indexing_follow_class_edits() {
    let mut p = page("<p class='a b a c'></p>", false);
    run(
        &mut p,
        r#"
        const e=document.querySelector("p"),t=e.classList;
        if(t.length!==3||t.item(0)!=="a"||t.item(2)!=="c"||t.item(3)!==null||t.item(-1)!==null)throw 1;
        if(t.replace("missing","d")||e.className!=="a b a c")throw 2;
        if(!t.replace("a","c")||e.className!=="c b"||t.length!==2)throw 3;
        if(!t.replace("b","c")||e.className!=="c"||t.item(0)!=="c")throw 4;
        if(!t.replace("c","d")||t.item(0)!=="d")throw 5;
        if(t.item({valueOf(){e.className="m n";return 1}})!=="n")throw 6;
        for(const action of [()=>t.replace("m",""),()=>t.replace("a b","a"),()=>t.replace("m"),()=>t.item()]){
            try{action();throw 7}catch(e){if(!(e instanceof Error))throw e}
        }
        if(e.className!=="m n")throw 8;
    "#,
    );
}

#[test]
fn live_members_attribute_value_stops_at_its_byte_bound() {
    let mut p = page("<p title=ok></p>", false);
    run(
        &mut p,
        r#"
        const e=document.querySelector("p"),a=e.attributes.title,text="é".repeat(524288);
        a.value=text;
        if(e.title!==text)throw 1;
        try{a.value=text+"x";throw 2}catch(err){
            if(!(err instanceof RangeError)||!err.message.includes("value"))throw err;
        }
        if(a.value!==text)throw 3;
        a.value="next";
        if(e.title!=="next")throw 4;
    "#,
    );
}

#[test]
fn inert_attributes_stop_at_the_name_or_value_byte_limit_and_continue() {
    let mut p = page("<p></p>", false);
    run(
        &mut p,
        r#"
        const x=document.querySelector("p"), name="é".repeat(512), value="é".repeat(524288);
        x.setAttribute(name,value);
        if(x.getAttribute(name)!==value)throw 1;
        for(const [key,text,reason] of [[name+"x","new","name"],[name,value+"x","value"]]){
            try{x.setAttribute(key,text);throw 2;}catch(e) {
                if(!(e instanceof RangeError) || !e.message.includes(reason))throw e;
            }
        }
        if(x.getAttribute(name)!==value)throw 3;
        x.setAttribute("next","ok");
        if(x.getAttribute("next")!=="ok")throw 4;
    "#,
    );
}

#[test]
fn inert_attributes_can_grow_past_a_parsed_start_tag() {
    let mut p = page("<div></div>", false);
    run(
        &mut p,
        r#"
        const x=document.querySelector("div");
        for(let i=0;i<257;i++)x.setAttribute("data-a"+i,i);
        if(x.getAttributeNames().length!==257 || x.getAttribute("data-a256")!=="256")throw 1;
        x.removeAttribute("data-a1");
        if(x.getAttributeNames().length!==256)throw 2;
    "#,
    );
}

#[test]
fn anchor_links_reflect_attributes_and_properties() {
    let mut p = page("<a></a>", false);
    run(
        &mut p,
        r#"
        for(const a of [document.querySelector("a"),document.createElement("a")]){
            if(!(a instanceof HTMLAnchorElement) || a.href!=="" || a.target!=="" || a.rel!=="")throw 1;
            a.setAttribute("HREF","/story");
            a.setAttribute("target","first");
            a.setAttribute("rel","initial");
            if(a.href!=="/story" || a.target!=="first" || a.rel!=="initial")throw 2;
            a.href="bad:example";
            a.target="_blank";
            a.rel="noopener";
            if(a.getAttribute("href")!=="bad:example" || a.getAttribute("target")!=="_blank" ||
               a.getAttribute("rel")!=="noopener" || String(a)!=="bad:example")throw 3;
            a.removeAttribute("href");
            if(a.tabIndex!==-1 || !a.toggleAttribute("href") || a.tabIndex!==0)throw 4;
            for (const name of ["href","target","rel"]) {
                const prop=Object.getOwnPropertyDescriptor(HTMLAnchorElement.prototype,name);
                for(const action of [()=>prop.get.call(document.body),()=>prop.set.call(document.body,"x")]){
                    try{action();throw 5}catch(err){if(!(err instanceof TypeError))throw err}
                }
            }
        }
    "#,
    );
}

#[test]
fn anchor_links_refuse_one_byte_past_the_attribute_bound() {
    let mut p = page("<a></a>", false);
    run(
        &mut p,
        r#"
        const a=document.querySelector("a"), text="é".repeat(524288);
        for(const name of ["href","target","rel"]){
            a[name]=text;
            if(a.getAttribute(name)!==text)throw 1;
            try{a[name]=text+"x";throw 2}catch(e){
                if(!(e instanceof RangeError)||!e.message.includes("value"))throw e;
            }
            if(a.getAttribute(name)!==text)throw 3;
            a.removeAttribute(name);
        }
        a.href="continued";
        if(a.href!=="continued")throw 4;
    "#,
    );
}

#[test]
fn dom_exception_constructor_codes_descriptors_and_receivers() {
    let mut p = page("<div></div>", false);
    run(
        &mut p,
        r#"
        const D=DOMException,e=new D(),named=new D("wrong","SyntaxError");
        if(!(e instanceof Error)||!(e instanceof D)||e.name!=="Error"||e.message!==""||e.code!==0)throw 1;
        class Special extends D{}
        const extra=new Special();
        if(!Error.isError(e)||!Error.isError(extra)||!(extra instanceof Special)||extra.name!=="Error")throw 9;
        if(named.name!=="SyntaxError"||named.code!==12||String(named)!=="SyntaxError: wrong"||
            Object.prototype.toString.call(named)!=="[object DOMException]")throw 2;
        if(D.SYNTAX_ERR!==12||named.DATA_CLONE_ERR!==25||D.INDEX_SIZE_ERR!==1||
            new D("","DataCloneError").code!==25||new D("","toString").code!==0||
            new D("","__proto__").code!==0||new D("","NotAllowedError").code!==0)throw 3;
        const code=Object.getOwnPropertyDescriptor(D,"SYNTAX_ERR");
        if(!code.enumerable||code.configurable||code.writable||Object.getPrototypeOf(D.prototype)!==Error.prototype)throw 4;
        for(const k of ["name","message","code"]){
            const d=Object.getOwnPropertyDescriptor(D.prototype,k);
            if(!d.enumerable||!d.configurable||d.set||Object.hasOwn(named,k))throw 5;
            try{d.get.call({});throw 6}catch(e){if(!(e instanceof TypeError))throw e}
        }
        for(const call of [()=>D(),()=>new D(Symbol()),()=>new D("",Symbol())]) {
            try{call();throw 7}catch(e){if(!(e instanceof TypeError))throw e}
        }
        let trace="";
        const converted=new D({toString(){trace+="m";return 1}},{toString(){trace+="n";return null}});
        if(trace!=="mn"||converted.name!=="null"||converted.message!=="1")throw 8;
    "#,
    );
}

#[test]
fn dom_exception_names_at_the_binding_boundary() {
    let mut p = page("<main><i></i></main><b></b>", false);
    run(
        &mut p,
        r#"
        const D=DOMException,m=document.querySelector("main"),b=document.querySelector("b");
        globalThis.DOMException=function(){throw 9};
        function fails(f,name,code){
            try{f();throw 1}catch(e){if(!(e instanceof D)||e.name!==name||e.code!==code)throw e}
        }
        fails(()=>m.appendChild(m),"HierarchyRequestError",3);
        fails(()=>m.removeChild(b),"NotFoundError",8);
        fails(()=>m.insertBefore(m.firstChild,b),"NotFoundError",8);
        fails(()=>document.createElement("a b"),"InvalidCharacterError",5);
        const svg="http://www.w3.org/2000/svg";
        for(const [uri,qualified] of [[null,"x:q"],["","a:b"],[svg,"xml:a"],[svg,"xmlns"],
            [svg,"xmlns:q"],["http://www.w3.org/2000/xmlns/","q"]])
            fails(()=>document.createElementNS(uri,qualified),"NamespaceError",14);
        for(const qualified of [":a","a:","bad name:x","xml: x","a:8"])
            fails(()=>document.createElementNS(null,qualified),"InvalidCharacterError",5);
        fails(()=>m.setAttribute("bad name","x"),"InvalidCharacterError",5);
        fails(()=>m.toggleAttribute(""),"InvalidCharacterError",5);
        fails(()=>document.documentElement.outerHTML="x","NoModificationAllowedError",7);
        fails(()=>m.matches("["),"SyntaxError",12);
        fails(()=>m.insertAdjacentText("none",""),"SyntaxError",12);
        fails(()=>m.dataset["wrong-key"]="x","SyntaxError",12);
        fails(()=>m.classList.replace("","x"),"SyntaxError",12);
        fails(()=>m.classList.add("x y"),"InvalidCharacterError",5);
        fails(()=>m.classList.replace(" ",""),"SyntaxError",12);
        fails(()=>m.classList.toggle("\ta"),"InvalidCharacterError",5);
        fails(()=>b.attachShadow({mode:"open"}),"NotSupportedError",9);
        fails(()=>atob("?"),"InvalidCharacterError",5);
        fails(()=>structuredClone(m),"DataCloneError",25);
        for(const f of [()=>m.classList.toggle(),()=>m.classList.contains(),()=>customElements.define(),
            ()=>customElements.define("invalid",null),()=>document.createElementNS(svg,"a:b"),()=>m.removeChild({}),()=>m.querySelector(),()=>m.setAttribute(),()=>m.setAttribute("href","x")]){
            try{f();throw 2}catch(e){if(!(e instanceof TypeError)||e instanceof D)throw e}
        }
        const original=new TypeError("HierarchyRequestError");
        try{m.classList.add({toString(){throw original}});throw 3}catch(e){if(e!==original)throw e}
        m.setAttribute("title","next");
        if(m.title!=="next")throw 4;
    "#,
    );
}

#[test]
fn dom_exception_registry_and_event_failures_keep_their_names() {
    let mut p = page("<form></form><button></button>", false);
    run(
        &mut p,
        r#"
        const D=DOMException,button=document.querySelector("button"),form=document.querySelector("form");
        function fails(f,name){
            try{f();throw 1}catch(e){if(!(e instanceof D)||e.name!==name)throw e}
        }
        class Box extends HTMLElement{}
        fails(()=>customElements.define("invalid",Box),"SyntaxError");
        customElements.define("x-box",Box);
        fails(()=>customElements.define("x-box",Box),"NotSupportedError");
        fails(()=>form.requestSubmit(button),"NotFoundError");
        let caught=false;
        button.addEventListener("x",e=>{
            fails(()=>button.dispatchEvent(e),"InvalidStateError");
            caught=true;
        });
        button.dispatchEvent(new Event("x"));
        if(!caught)throw 2;
    "#,
    );
}
