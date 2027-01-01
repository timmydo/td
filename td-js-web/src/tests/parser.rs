use super::*;

#[test]
fn inert_documents_share_the_active_title_and_section_rules() {
    let mut p = page("<title>original</title><b id='key'></b>", false);
    run(
        &mut p,
        r##"
        const parser=new DOMParser(), doc=parser.parseFromString(
            '<title>\n  a    b \t </title><p id=key></p><em id=key></em>', "text/html");
        if(doc.title!=="a b" || doc.head.firstChild.textContent!=="\n  a    b \t ")throw 1;
        const child=doc.createElement("i");
        child.textContent="ignored";
        doc.head.firstChild.appendChild(child);
        if(doc.title!=="a b")throw 2;
        doc.title="  new\t value ";
        if(doc.title!=="new value" || doc.head.firstChild.textContent!=="  new\t value ")throw 3;
        if(doc.getElementById("key")!==doc.body.firstChild || doc.getElementById("")!==null)throw 4;
        doc.body.firstChild.remove();
        if(doc.getElementById("key")!==doc.body.lastChild || document.getElementById("key").localName!=="b")throw 5;
        const fresh=document.implementation.createHTMLDocument();
        if(fresh.head.firstChild || fresh.title!=="")throw 6;
        if(document.implementation.createHTMLDocument("  a\tb ").title!=="a b")throw 7;
        const frames=fresh.createElement("frameset");
        fresh.documentElement.replaceChild(frames,fresh.body);
        if(fresh.body!==frames)throw 8;
        const section=fresh.createElement("section");
        section.append(fresh.head,fresh.createElement("body"));
        fresh.replaceChild(section,fresh.documentElement);
        if(fresh.head!==null || fresh.body!==null || document.title!=="original")throw 9;
    "##,
    );
}

#[test]
fn copying_inert_nodes_upgrades_only_the_import_into_the_active_page() {
    let mut p = page("", false);
    run(
        &mut p,
        r##"
        let called=0;
        class Item extends HTMLElement {constructor(){super();called++}}
        customElements.define("chart-item",Item);
        const doc=new DOMParser().parseFromString("<p><chart-item></chart-item></p>","text/html");
        const copy=doc.body.firstChild.cloneNode(true);
        if(called || copy.ownerDocument!==doc || copy.firstChild.ownerDocument!==doc ||
            copy.firstChild instanceof Item)throw 1;
        const active=document.importNode(copy,true);
        if(called!==1 || active.firstChild.ownerDocument!==document || !(active.firstChild instanceof Item))throw 2;
        const back=doc.importNode(active,true);
        if(called!==1 || back.firstChild.ownerDocument!==doc || back.firstChild instanceof Item)throw 3;
    "##,
    );
}

#[test]
fn html_parser_keeps_head_body_and_queries_in_the_detached_document() {
    let mut p = page("<title>active</title><p id=label>outer</p>", false);
    run(
        &mut p,
        r##"
        const parser=new DOMParser(), doc=parser.parseFromString(
            '<!doctype html><title>chart</title><body><p id=label>1 &amp; 2 <b data-x="3">commits</b><noscript><em>offline</em></noscript>',
            'text/html'
        );
        if(!(doc instanceof Document) || doc===document || doc.defaultView!==null ||
           doc.nodeType!==9 || doc.nodeName!=="#document" || doc.ownerDocument!==null ||
           doc.readyState!=="complete" || doc.textContent!==null)throw 1;
        if(!doc.isConnected || !doc.body.isConnected || doc.documentElement.parentNode!==doc || doc.head.parentElement!==doc.documentElement ||
           doc.body.ownerDocument!==doc || doc.head.firstChild.textContent!=="chart")throw 2;
        const label=doc.getElementById("label");
        if(label!==doc.querySelector("#label") || label.ownerDocument!==doc || label.getRootNode()!==doc ||
           label.firstChild.textContent!=="1 & 2 " || label.childNodes[1].attributes[0].value!=="3" ||
           doc.querySelector("noscript em").textContent!=="offline")throw 3;
        if(document.getElementById("label").textContent!=="outer" || document.title!=="active")throw 4;
        const fresh=document.implementation.createHTMLDocument("<i>literal</i>");
        if(fresh.title!=="<i>literal</i>" || fresh.body.childNodes.length || fresh.querySelector("i"))throw 5;
        const detached=doc.body.removeChild(label);
        if(detached.ownerDocument!==doc || detached.lastChild.ownerDocument!==doc)throw 8;
        const extra=doc.createElement("div");
        extra.innerHTML="<b>foreign</b>";
        const child=extra.firstChild;
        extra.textContent="";
        if(child.ownerDocument!==doc)throw 9;
        document.body.appendChild(extra);
        extra.remove();
        if(extra.ownerDocument!==document)throw 10;
        const text=fresh.createTextNode("new");
        if(text.ownerDocument!==fresh)throw 6;
        fresh.body.appendChild(text);
        document.body.appendChild(label);
        if(label.ownerDocument!==document || doc.getElementById("label")!==null ||
           fresh.body.textContent!=="new" || fresh.title!=="<i>literal</i>")throw 7;
    "##,
    );
}

#[test]
fn inert_html_neither_runs_code_nor_grants_active_document_operations() {
    let mut p = page("<title>active</title><p>outer</p>", false);
    run(
        &mut p,
        r##"
        let ran=0;
        customElements.define("x-inert",class extends HTMLElement{constructor(){super();ran++;}});
        const parse=s=>new DOMParser().parseFromString(s,"text/html");
        const doc=parse('<body><x-inert></x-inert><script>ran++</script><div onclick="ran++">go</div>');
        if(ran || doc.currentScript!==null || doc.activeElement!==doc.body)throw 1;
        doc.body.lastChild.innerHTML="<x-inert></x-inert><noscript><b>label</b></noscript>";
        if(ran || !doc.querySelector("noscript b"))throw 9;
        doc.title="inert";
        if(document.title!=="active" || doc.title!=="inert")throw 2;
        document.body.appendChild(doc.querySelector("script"));
        if(ran)throw 3;
        for(const text of ["<base href='/'>","<img src=x>","<script src=x></script>","<form></form>","<template><iframe src=x></iframe></template>"]){
            try{parse(text);throw 4}catch(e){if(!(e instanceof TypeError))throw e}
        }
        if(ran || document.querySelector("x-inert"))throw 5;
        for(const op of [()=>new DOMParser().parseFromString("x","image/svg+xml"),
                 ()=>new DOMParser().parseFromString("x"),
                 ()=>DOMParser.prototype.parseFromString.call({},"x","text/html"),
                 ()=>document.implementation.createHTMLDocument.call({})]) {
            try{op();throw 6}catch(e){if(!(e instanceof TypeError))throw e}
        }
        try{document.body.appendChild(doc);throw 7}catch(e){if(e.name!=="HierarchyRequestError")throw e}
        try{doc.cloneNode();throw 8}catch(e){if(e.name!=="NotSupportedError")throw e}
    "##,
    );
}

#[test]
fn detached_document_wrappers_follow_reachable_descendants_across_collection() {
    let mut p = page("", false);
    run(
        &mut p,
        r##"
        const parser=new DOMParser();
        const kept=parser.parseFromString("<b>first</b>","text/html").body.firstChild;
        const orphan=(()=>{
            const doc=parser.parseFromString("<title>removed</title><p><i>child</i></p>", "text/html");
            return doc.body.removeChild(doc.body.firstChild).firstChild;
        })();
        const churn=()=>{for(let i=0;i<60;i++)parser.parseFromString("<i>extra</i>","text/html")};
        churn();
    "##,
    );
    for _ in 0..4 {
        run(&mut p, "churn()");
    }
    run(
        &mut p,
        r##"
        if(orphan.ownerDocument.title!=="removed" || orphan.ownerDocument.body.firstChild!==null ||
           orphan.parentNode.ownerDocument!==orphan.ownerDocument || orphan.textContent!=="child")throw 2;
        if(kept.ownerDocument.body.firstChild!==kept || kept.textContent!=="first" ||
           kept.getRootNode().nodeType!==9 || document.querySelector("b"))throw 1;
    "##,
    );
}
