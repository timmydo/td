use super::*;

#[path = "copies.rs"]
mod copies;
#[path = "parser.rs"]
mod parser;

#[test]
fn markup_context_and_escaping() {
    let mut p = page("<main id=m></main><p>outside</p>", false);
    run(
        &mut p,
        r#"
        const m=document.getElementById("m");
        m.innerHTML='<table><tr><td>Hi</table><svg viewBox="0 0 1 1"><path/></svg>';
        if(m.outerHTML!=='<main id="m"><table><tbody><tr><td>Hi</td></tr></tbody></table><svg viewBox="0 0 1 1"><path></path></svg></main>')throw 1;
        const table=m.firstChild, svg=m.lastChild;
        table.innerHTML='<tr><td>x<td>y';
        if(table.innerHTML!=='<tbody><tr><td>x</td><td>y</td></tr></tbody>')throw 2;
        svg.innerHTML='<linearGradient xml:lang="fr"/>';
        if(svg.innerHTML!=='<linearGradient xml:lang="fr"></linearGradient>')throw 3;
        m.innerHTML='\ufeff&lt;&amp;&gt;&nbsp;<!--ok--><br><b title="&lt;&quot;&gt;&amp;&nbsp;">é</b>';
        if(m.innerHTML!=='\ufeff&lt;&amp;&gt;&nbsp;<!--ok--><br><b title="&lt;&quot;&gt;&amp;&nbsp;">é</b>')throw 4;
        const br=m.querySelector("br");
        br.append("nothing");
        if(br.innerHTML!=="" || br.outerHTML!=="<br>")throw 5;
        m.innerHTML='<textarea></textarea><noscript></noscript><style></style>';
        m.firstChild.innerHTML="<b>&amp;</b>";
        if(m.firstChild.innerHTML!=="&lt;b&gt;&amp;&lt;/b&gt;")throw 6;
        const raw="<b>&amp;</b>";
        m.firstChild.nextSibling.innerHTML=raw;
        m.lastChild.innerHTML=raw;
        if(m.lastChild.innerHTML!==raw || m.firstChild.nextSibling.innerHTML!==raw)throw 7;
        m.innerHTML="\ud800";
        if(m.textContent!=="\ufffd")throw 8;
        m.innerHTML=null;
        if(m.firstChild!==null || m.outerHTML!=='<main id="m"></main>')throw 9;
    "#,
    );
}

#[test]
fn adjacent_positions_and_observer_identity() {
    let mut p = page("<main id=m><p>old</p></main>", true);
    run(
        &mut p,
        r#"
        const m=document.getElementById("m"), p=m.firstChild, old=p.firstChild;
        const seen=[];
        const mo=new MutationObserver(list=>seen.push(...list));
        mo.observe(m,{subtree:true,childList:true});
        p.innerHTML="<em>X</em>!";
        const em=p.firstChild;
        String.prototype.toLowerCase=()=>{throw 0};
        if(p.insertAdjacentHTML("beforeBEGIN","<b>A</b>")!==undefined)throw 1;
        p.insertAdjacentHTML("afterBEGIN","a");
        p.insertAdjacentHTML("BeforeEnd","b");
        p.insertAdjacentHTML("AFTEREND","<!--B-->");
        if(m.innerHTML!=="<b>A</b><p>a<em>X</em>!b</p><!--B-->")throw 2;
        p.outerHTML="<i>ok</i>!";
        if(p.isConnected || p.innerHTML!=="a<em>X</em>!b")throw 3;
        if(m.innerHTML!=="<b>A</b><i>ok</i>!<!--B-->")throw 4;
        p.outerHTML=null;
        if(p.firstElementChild!==em)throw 5;
    "#,
    );
    run(
        &mut p,
        r#"
        if(seen.length!==6 || seen[0].target!==p || seen[0].addedNodes[0]!==em ||
           seen[0].removedNodes[0]!==old || seen[1].nextSibling!==p ||
           seen[2].nextSibling!==em || seen[4].previousSibling!==p)throw 1;
        const r=seen[5];
        if(r.target!==m||r.removedNodes[0]!==p||r.addedNodes.length!==2 ||
           r.previousSibling!==m.firstChild||r.nextSibling!==m.lastChild)throw 2;
        m.firstChild.outerHTML=null;
        if(m.firstChild!==r.addedNodes[0])throw 3;
    "#,
    );
}

#[test]
fn conversion_precedes_context_choice_and_invalid_positions_throw() {
    let mut p = page("<div id=a><p>x</p></div><div id=b></div>", false);
    run(
        &mut p,
        r#"
        const a=document.getElementById('a'), b=document.getElementById('b'), p=a.firstChild;
        const log=[];
        p.insertAdjacentHTML({toString(){log.push(1);return 'afterend'}},
            {toString(){log.push(2);b.append(p);return '<i>y</i>'}});
        if(a.firstChild!==null || b.innerHTML!=="<p>x</p><i>y</i>" || log+""!=="1,2")throw 1;
        p.outerHTML={toString(){p.remove();return '<b>z</b>'}};
        if(b.innerHTML!=="<i>y</i>"||p.innerHTML!=="x")throw 2;
        const root=document.body.parentNode;
        for(const call of [()=>p.insertAdjacentHTML('afterend',''),()=>root.outerHTML='',
            ()=>root.insertAdjacentHTML('beforebegin','')]){
            try{call();throw 3}catch(e){if(!(e instanceof DOMException&&e.name==="NoModificationAllowedError"))throw e}
        }
        for(const call of [()=>a.insertAdjacentHTML('beforeend'),
            ()=>a.innerHTML=Symbol(),()=>a.insertAdjacentHTML.call({},'beforeend','ok')]){
            try{call();throw 3}catch(e){if(!(e instanceof TypeError))throw e}
        }
        try{a.insertAdjacentHTML("before end",{toString(){log.push(3);return ""}});throw 4}
        catch(e){if(!(e instanceof DOMException&&e.name==="SyntaxError"))throw e}
        if(log+""!=="1,2,3")throw 5;
        a.insertAdjacentHTML("afterbegin",null);
        if(a.innerHTML!=="null")throw 6;
        document.body.insertAdjacentHTML('beforebegin','<b>before</b>');
        if(document.body.previousSibling.outerHTML!=='<b>before</b>')throw 7;
    "#,
    );
}

#[test]
fn replacements_under_html_and_fragment_parents() {
    let mut p = page("<body><main></main></body>", false);
    run(
        &mut p,
        r#"
        const root=document.body.parentNode;
        document.body.outerHTML="<body><div></div></body>";
        if(document.body.innerHTML!=="<div></div>")throw 1;
        root.insertAdjacentHTML("beforeend","<i>foo</i>");
        if(root.lastChild.outerHTML!=="<i>foo</i>")throw 2;
        const child=document.body.firstChild;
        try{child.append("a",child);throw 3}catch(e){if(!(e instanceof DOMException&&e.name==="HierarchyRequestError"))throw e}
        const f=child.parentNode;
        if(f.nodeType!==11)throw 4;
        child.outerHTML="<b>bar</b>";
        if(child.parentNode!==null||f.lastChild.outerHTML!=="<b>bar</b>")throw 5;
    "#,
    );
}

#[test]
fn serialization_omits_private_input_attributes_and_live_edits() {
    let mut p=page("<main nonce=private id=m><input type=password value=secret><script nonce=token></script></main>",false);
    run(
        &mut p,
        r#"
        const m=document.getElementById('m');
        if(m.outerHTML!=='<main id="m"><input type="password"><script></script></main>')throw 1;
        m.innerHTML='<input value=initial id=t><input type=checkbox checked id=c>'+
            '<input autocomplete=one-time-code value=private><input type=hidden value=private>'+
            '<template id=h><input type=password value=private><b nonce=private>ok</b></template>';
        const t=document.getElementById('t'), c=document.querySelector('#c');
        if(t.value!=="initial"||!c.checked||m.querySelector(":checked")!==c)throw 2;
        t.value="edited";c.checked=false;
        if(m.outerHTML.includes("private")||m.outerHTML.includes("edited"))throw 3;
        if(t.outerHTML!=='<input value="initial" id="t">'||c.outerHTML!=='<input type="checkbox" checked="" id="c">')throw 4;
        const h=m.lastChild;
        if(h.firstChild!==null || h.innerHTML!=='<input type="password"><b>ok</b>')throw 5;
        h.innerHTML="<template><b>nested</b></template><i>test</i>";
        if(h.innerHTML!=="<template><b>nested</b></template><i>test</i>"||m.querySelector("i"))throw 6;
    "#,
    );
    let t = by_id(p.document(), "t");
    assert_eq!(p.control(t), Some(Control::Text("edited")));
    assert_eq!(
        p.control(by_id(p.document(), "c")),
        Some(Control::Checkbox(false))
    );
}

#[test]
fn fragments_do_not_run_script_or_handlers_even_after_moves() {
    let mut h = Clock::default();
    let mut session = load(
        r#"<main id=m></main><script>
        let runs=0;
        const m=document.getElementById("m");
        m.innerHTML='<script>runs++</scr'+'ipt><button id=b onclick="runs++">go</button>';
        const s=m.firstChild;
        if(s.innerHTML!=="runs++")throw 1;
        m.appendChild(s);
        m.insertAdjacentHTML('beforeend','<script>runs++</scr'+'ipt>');
        m.lastChild.outerHTML='<script>runs++</scr'+'ipt>';
        m.firstChild.addEventListener("click",()=>m.id="runs"+runs);
    </script><script>if(runs!==0)throw 2;</script>"#,
        &mut h,
    )
    .unwrap()
    .unwrap();
    let budget = Budget::new(4 << 20).unwrap();
    let before = session.snapshot(&budget).unwrap();
    assert!(!session.click(&mut h, by_id(&before, "b")).unwrap());
    assert_eq!(session.errors(), 0);
    let after = session.snapshot(&budget).unwrap();
    assert_eq!(by_id(&before, "m"), by_id(&after, "runs0"));
}

#[test]
fn rejected_markup_leaves_no_nodes_controls_or_records() {
    let mut p = page("<main id=m><b>old</b></main>", false);
    let count = p.dom.tree.live_nodes();
    run(
        &mut p,
        r#"
        const m=document.getElementById("m"), old=m.firstChild;
        const mo=new MutationObserver(()=>{throw 100});
        mo.observe(m,{childList:true,subtree:true});
        for(const markup of ['<area HREF=/x>', '<a href=x ping=y>', '<a href=x download>', '<svg><a href=x></a></svg>', '<input formaction=x>', '<form id=f>', '<button form=x>',
            '<base href=x>','<meta http-equiv=refresh>','<script src=x></script>',
            '<img srcset=x>', '<iframe srcdoc=x>', '<template><template><svg><a xlink:href="x"/></svg></template></template>']){
            for(const set of [s=>m.innerHTML=s,s=>old.outerHTML=s,s=>old.insertAdjacentHTML("afterend",s)]) {
                try{set("<input id=x value=y>"+markup);throw 1}catch(e){if(!(e instanceof TypeError))throw e}
            }
        }
        if(m.firstChild!==old || m.innerHTML!=="<b>old</b>" || mo.takeRecords().length)throw 2;
    "#,
    );
    assert!(!p.dirty());
    assert_eq!(p.dom.tree.live_nodes(), count);
    assert_eq!(p.dom.controls.len(), 0);
}

#[test]
fn repeated_fragment_edits_reclaim_detached_controls_and_keep_observed_nodes() {
    let mut p = page("<main id=m></main>", false);
    let initial = p.dom.tree.live_nodes();
    run(
        &mut p,
        r#"
        const list=document.getElementById('m');
        const row='<label><input value=x><span>title</span></label>';
        const render=()=>{list.innerHTML=row.repeat(16)};
        render();
        let retained=list.firstChild.firstChild;
        retained.value="keep";
    "#,
    );
    let mut h = Clock::default();
    for _ in 0..12 {
        let mut outcome = p.run_script(&mut h, b"render()", 5000).unwrap();
        while outcome == Outcome::Suspended {
            outcome = p.resume(&mut h, 5000).unwrap();
        }
        assert_eq!(outcome, Outcome::Normal);
        assert_eq!(p.dom.tree.live_nodes(), initial + 68);
        assert_eq!(p.dom.controls.len(), 17);
    }
    run(
        &mut p,
        r#"
        if(retained.value!=="keep" || retained.isConnected ||
           retained.parentNode.outerHTML!=='<label><input value="x"><span>title</span></label>')throw 1;
        retained=null;render();
    "#,
    );
    assert_eq!(p.dom.tree.live_nodes(), initial + 64);
    assert_eq!(p.dom.controls.len(), 16);
}

#[test]
fn fragment_limits_refuse_before_publication() {
    let budget = Budget::new(32 << 20).unwrap();
    let limits = ParseLimits {
        input: 128,
        depth: 8,
        ..ParseLimits::default()
    };
    let (doc, _) = parse_with_options(
        "<main><p id=m>x</p></main>",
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
    let count = p.dom.tree.live_nodes();
    run(
        &mut p,
        r#"
        const m=document.getElementById('m');
        try{m.innerHTML='é'.repeat(65);throw 1}catch(e){if(!(e instanceof RangeError))throw e}
        for(const insert of [s=>m.innerHTML=s,s=>m.insertAdjacentHTML('beforeend',s)]) {
            try{insert('<i>'.repeat(5));throw 2}catch(e){if(!(e instanceof DOMException&&e.name==="HierarchyRequestError"))throw e}
        }
        if(m.innerHTML!=='x')throw 3;
        try{document.body.insertAdjacentHTML("beforebegin","<i>".repeat(10));throw 4}
        catch(e){if(!(e instanceof DOMException&&e.name==="HierarchyRequestError"))throw e}
    "#,
    );
    assert_eq!(p.dom.tree.live_nodes(), count);
    assert!(!p.dirty());
    run(
        &mut p,
        r#"
        m.innerHTML="&".repeat(64);
        try{m.innerHTML;throw 1}catch(e){if(!(e instanceof RangeError))throw e}
        if(m.textContent.length!==64)throw 2;
    "#,
    );
}

#[test]
fn anchor_links_in_written_html_keep_navigation_attributes() {
    let mut p = page("<main></main>", false);
    run(
        &mut p,
        r#"
        const m=document.querySelector("main"), text='<a HREF="/x" target="_blank" rel="noopener">story</a>';
        m.innerHTML=text;
        m.firstChild.outerHTML=text;
        m.insertAdjacentHTML("beforeend",text);
        if(m.querySelectorAll("a").length!==2)throw 1;
        for(const a of [m.firstChild,m.lastChild]) {
            if(a.href!=="/x" || a.target!=="_blank" || a.rel!=="noopener" || a.textContent!=="story")throw 2;
        }
    "#,
    );
}
