use super::*;

#[test]
fn template_content_is_a_live_fragment_separate_from_the_child_list() {
    let mut p = page(
        "<template><b>old</b><template><i>inside</i></template></template><main></main>",
        false,
    );
    run(
        &mut p,
        r#"
        const t=document.querySelector("template"), f=t.content;
        if(!(t instanceof HTMLTemplateElement)||!(t instanceof HTMLElement)||
           !(f instanceof DocumentFragment)||f!==t.content||f.parentNode||f.isConnected)throw 1;
        if(t.firstChild||t.querySelector("b")||document.querySelector("b")||
           f.querySelector("i")||f.querySelector("template").content.firstChild.textContent!=="inside")throw 2;
        const copy=t.cloneNode(true), plain=t.cloneNode();
        if(plain.content.firstChild||plain.content===f||copy.content===f||
           copy.content.firstChild===f.firstChild||copy.innerHTML!==t.innerHTML)throw 3;
        t.innerHTML="<em>new</em>";
        if(t.content!==f||f.firstChild.localName!=="em"||copy.content.firstChild.textContent!=="old")throw 4;
        const made=document.createElement("TEMPLATE");
        made.content.appendChild(document.createElement("span"));
        made.content.firstChild.textContent="ok";
        const main=document.querySelector("main");
        main.appendChild(made.content.cloneNode(true));
        if(main.innerHTML!=="<span>ok</span>"||made.innerHTML!==main.innerHTML)throw 5;
        main.appendChild(f);
        if(t.innerHTML!==""||f.firstChild||!main.lastChild.isConnected)throw 6;
        const read=Object.getOwnPropertyDescriptor(HTMLTemplateElement.prototype,"content").get;
        for(const other of [main,f,Object.create(HTMLTemplateElement.prototype)]){
            let refused=false;
            try{read.call(other)}catch(e){refused=e instanceof TypeError}
            if(!refused)throw 7;
        }
        let prevented=false;
        try{f.appendChild(t)}catch(e){prevented=e.name==="HierarchyRequestError"}
        if(!prevented||t.content!==f||f.firstChild)throw 8;
    "#,
    );
}

#[test]
fn copied_nodes_keep_kind_namespace_and_independent_children() {
    let mut p=page("<!doctype html><main id=m title=before>start<!--note--><b>label</b><svg><linearGradient xml:lang=fr /></svg><template><i>later</i></template></main>",false);
    run(
        &mut p,
        r#"
        const m=document.querySelector("main");
        let clicks=0;
        m.addEventListener("click",()=>clicks++);
        const observer=new MutationObserver(()=>{});
        observer.observe(m,{childList:true,subtree:true,attributes:true});
        for(const copy of [(n,d)=>n.cloneNode(d),(n,d)=>document.importNode(n,d)]){
            const shallow=copy(m),deep=copy(m,true);
            if(shallow.title!=="before"||shallow.firstChild||shallow.parentNode||shallow===m)throw 1;
            if(deep.ownerDocument!==document||deep.outerHTML!==m.outerHTML||deep.firstChild===m.firstChild)throw 2;
            const gradient=deep.querySelector("svg").firstChild;
            if(gradient.localName!=="linearGradient"||gradient.namespaceURI!=="http://www.w3.org/2000/svg")throw 3;
            deep.title="copy";
            deep.querySelector("b").textContent="different";
            deep.firstChild.data="other";
            if(m.firstChild.data!=="start"||m.title!=="before"||m.querySelector("b").textContent!=="label")throw 4;
            if(copy(m.firstChild).data!=="start"||copy(m.firstChild.nextSibling).data!=="note")throw 5;
            const f=document.createDocumentFragment();
            f.append(deep);
            if(copy(f,true).firstChild.title!=="copy"||copy(f).firstChild)throw 6;
            if(copy(document.firstChild).nodeType!==10)throw 7;
            deep.dispatchEvent(new Event("click"));
            if(clicks||observer.takeRecords().length)throw 8;
        }
    "#,
    );
    assert_eq!(first(p.document(), by_id(p.document(), "m")), "start");
    assert_eq!(p.dom.tree.dropped_records(), 0);
}

#[test]
fn copied_fields_keep_only_public_values_and_clear_private_defaults() {
    let mut p = page(
        r#"<section><div><input type=password value=secret><input autocomplete=one-time-code value=secret>
        <input type=hidden value=secret><input type=file value=secret><textarea>secret</textarea>
        <input id=q value=default><input type=checkbox checked></div><b nonce=secret>ok</b></section>"#,
        false,
    );
    run(
        &mut p,
        r#"
        const m=document.querySelector("section"), q=document.getElementById("q");
        q.value="edited";
        m.querySelector("input[type=checkbox]").checked=false;
        for(const n of [m.cloneNode(true),document.importNode(m,true)]){
            if(n.outerHTML.includes("secret")||n.querySelector("textarea").textContent)throw 1;
            const inputs=n.querySelectorAll("input");
            for(let i=0;i<4;i++)if(inputs[i].value||inputs[i].getAttribute("value")!==null||
                inputs[i].getAttributeNames().includes("value"))throw 2;
            if(inputs[4].value!=="edited"||inputs[4].getAttribute("value")!=="default"||
                inputs[5].checked||!inputs[5].hasAttribute("checked"))throw 3;
            inputs[4].value="own";
            if(q.value!=="edited"||m.querySelector("textarea").textContent!=="secret")throw 4;
            document.body.append(n);
        }
    "#,
    );
    let doc = p.document();
    let copies = doc
        .nodes()
        .filter_map(|(_, n)| n.element())
        .filter(|e| e.name == "input" && e.attribute("type") == Some("password"))
        .collect::<Vec<_>>();
    assert_eq!(copies.len(), 3);
    assert_eq!(
        copies
            .iter()
            .filter(|e| e.attribute("value").is_some())
            .count(),
        1
    );
    assert_eq!(
        doc.nodes()
            .filter_map(|(_, n)| n.element())
            .filter(|e| e.attribute("nonce").is_some())
            .count(),
        1
    );
}

#[test]
fn copied_nodes_reject_shadow_roots_forms_and_fetches_without_publishing() {
    let mut p=page("<main><div><img src=/image></div><form></form><template><img src=/nested></template></main>",false);
    run(
        &mut p,
        r#"
        const m=document.querySelector("main"),root=m.attachShadow({mode:"open"});
        root.append("private");
        if(m.cloneNode().shadowRoot)throw 1;
    "#,
    );
    let records = p.dom.tree.record_count();
    let before = p.dom.tree.live_nodes();
    run(
        &mut p,
        r#"
        for(const n of [document,root,m,m.querySelector("form"),m.querySelector("template")]){
            for(const copy of [()=>n.cloneNode(true),()=>document.importNode(n,true)]){
                try{copy();throw 1}catch(e){
                    if(n===document||n===root){
                        if(!(e instanceof DOMException)||e.name!=="NotSupportedError"||e.code!==9)throw e;
                    } else if(!(e instanceof TypeError))throw e;
                }
            }
        }
        if(root.textContent!=="private")throw 2;
    "#,
    );
    assert_eq!(p.dom.tree.live_nodes(), before);
    assert_eq!(p.dom.tree.record_count(), records);
}

#[test]
fn copied_nodes_stop_at_one_tree_limit_and_can_continue() {
    let budget = Budget::new(32 << 20).unwrap();
    let limits = ParseLimits {
        nodes: 11,
        ..ParseLimits::default()
    };
    let (doc, _) = parse_with_options(
        "<main><b>text</b></main>",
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
    assert_eq!(p.dom.tree.live_nodes(), 7);
    run(
        &mut p,
        r#"
        const m=document.querySelector("main"), copy=m.cloneNode(true);
        try{document.importNode(m.firstChild,true);throw 1}catch(e){
            if(!(e instanceof RangeError)||!e.message.includes("node"))throw e;
        }
        const last=document.importNode(m);
        if(copy.textContent!=="text"||last.firstChild)throw 2;
    "#,
    );
    assert_eq!(p.dom.tree.live_nodes(), 11);
    assert_eq!(p.dom.tree.record_count(), 0);
}

#[test]
fn copied_nodes_respect_caller_attribute_and_byte_budgets() {
    use td_html::html5::{ATTRIBUTE_CHARGE, BYTE_CHARGE, NODE_CHARGE};
    let charged = NODE_CHARGE + 4 * BYTE_CHARGE + ATTRIBUTE_CHARGE + 2 * BYTE_CHARGE;
    let before = page("<main a=x></main>", false).dom.tree.live_bytes();
    for (attributes, bytes, limit) in [
        (2, usize::MAX, "attribute"),
        (usize::MAX, before + charged, "byte"),
    ] {
        let budget = Budget::new(32 << 20).unwrap();
        let (doc, _) = parse_with_options(
            "<main a=x></main>",
            ParseLimits::default(),
            &budget,
            ParseOptions { scripting: true },
        );
        let mut p = Page::new(
            doc.unwrap(),
            ParseLimits {
                attributes,
                bytes,
                ..ParseLimits::default()
            },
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
            const m=document.querySelector("main"), copy=m.cloneNode();
            if(copy.getAttribute("a")!=="x")throw 1;
            let reason="";
            try{m.cloneNode();throw 2}catch(e){if(!(e instanceof RangeError))throw e;reason=e.message}
        "#,
        );
        run(
            &mut p,
            if limit == "attribute" {
                r#"if(!reason.includes("attribute"))throw 3;"#
            } else {
                r#"if(!reason.includes("byte"))throw 4;"#
            },
        );
        assert_eq!(p.dom.tree.live_bytes(), before + charged);
        assert_eq!(p.dom.tree.live_nodes(), 6);
        assert_eq!(p.dom.tree.record_count(), 0);
    }
}

#[test]
fn copy_review_page_memory_is_not_a_catchable_document_limit() {
    for field in [false, true] {
        let data = "s".repeat(800_000);
        let mut p = if field {
            let mut p = page("<main><input id=q></main>", false);
            let id = by_id(p.document(), "q");
            assert!(p
                .dom
                .controls
                .write(id, Control::Text(&data), true)
                .unwrap());
            p
        } else {
            page(&format!("<main>{data}</main>"), false)
        };
        run(&mut p, r#"const m=document.querySelector("main");"#);
        let budget = p.dom.tree.budget();
        let _hold = budget
            .charge(budget.limit() - budget.used() - (256 << 10))
            .unwrap();
        let mut host = Clock::default();
        let mut out = p.run_script(&mut host, b"try{m.cloneNode(true)}catch(e){}", 1_000_000);
        while out == Ok(Outcome::Suspended) {
            out = p.resume(&mut host, 1_000_000);
        }
        assert_eq!(out, Err(Termination::OutOfMemory), "field {field}");
    }
}

#[test]
fn copy_review_upgrades_a_detached_subtree_once() {
    let mut p = page("<main><x-item>old</x-item></main>", false);
    run(
        &mut p,
        r#"
        let made=0,arrived=0;
        class Item extends HTMLElement{
            constructor(){super(); made++}
            connectedCallback(){arrived++}
        }
        customElements.define("x-item",Item);
        const m=document.querySelector("main"),copy=m.cloneNode(true),imported=document.importNode(m,true);
        if(!(copy.firstChild instanceof Item)||!(imported.firstChild instanceof Item)||made!==3||arrived!==1)throw 1;
        document.body.append(copy,imported);
        if(made!==3||arrived!==3)throw 2;
    "#,
    );
}

#[test]
fn copy_review_control_copy_checks_deadlines_before_adding_every_field() {
    struct Deadline(u64);
    impl PageHost for Deadline {}
    impl Host for Deadline {
        fn now(&mut self) -> u64 {
            self.0 += 1;
            self.0
        }
        fn deadline(&self) -> Option<u64> {
            Some(300)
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
    let mut p = page(
        &format!("<main>{}</main>", "<input value=x>".repeat(200)),
        false,
    );
    run(&mut p, r#"const m=document.querySelector("main");"#);
    assert_eq!(
        p.run_script(&mut Deadline(0), b"m.cloneNode(true)", u64::MAX),
        Err(Termination::Deadline)
    );
    assert!(
        p.dom.controls.len() < 400,
        "refused only after copying every field"
    );
}

#[test]
fn copied_controls_in_reused_low_slots_keep_other_fields_in_order() {
    let mut p=page("<input id=first value=f><b>free</b><input id=mid value=m><i>free</i><input id=last value=l>",false);
    run(
        &mut p,
        r#"
        const first=document.getElementById("first"),mid=document.getElementById("mid"),last=document.getElementById("last");
        last.value="edited";
        document.querySelector("b").textContent="";
        document.querySelector("i").textContent="";
        const a=last.cloneNode(),b=first.cloneNode();
        if(a.value!=="edited"||b.value!=="f")throw 1;
        a.value="independent";
        b.value="own";
        if(first.value!=="f"||mid.value!=="m"||last.value!=="edited")throw 2;
        a.id="a";b.id="b";
        document.body.append(a,b);
    "#,
    );
    let doc = p.document();
    assert!(by_id(doc, "a").index() < by_id(doc, "mid").index());
    assert!(by_id(doc, "b").index() < by_id(doc, "last").index());
    assert_eq!(p.dom.controls.len(), 5);
}
