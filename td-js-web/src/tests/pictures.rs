use super::*;

const KEY: u64 = 0x494d47;

fn start(markup: &str, isolated: bool) -> (Clock, Storage, StoredSession) {
    let mut host = Clock::default();
    let memory = Budget::new(32 << 20).unwrap();
    let mut storage = Storage::new(&memory).unwrap();
    let mut queue = Session::prepare_scripts(
        markup,
        &memory,
        &mut host,
        false,
        "https://app.test/path/page",
    )
    .unwrap()
    .unwrap();
    if isolated {
        queue.isolate(crate::isolate::Link {
            key: KEY,
            call: super::isolate::relay,
        });
    }
    let session = storage
        .start(
            "https://app.test",
            3,
            queue,
            EngineOptions {
                hash_key: [21, 42],
                print: false,
                stress: false,
                verify: true,
            },
            &mut host,
        )
        .unwrap()
        .unwrap();
    (host, storage, session)
}

#[test]
fn images_reflect_live_references_and_source_sets() {
    for isolated in [false, true] {
        let (_, _, mut page) = start(
            r#"<base href=/assets/><body><script>
        const img=document.createElement("img"), picture=document.createElement("picture"),
            src=document.createElement("source");
        img.id="im";src.id="src";
        if(img.src!=="" || img.srcset!=="" || src.srcset!=="") throw 1;
        img.src="a b.png";img.srcset="1.png 1x, 2.png 2x";
        src.srcset="small.png 1x";
        if(img.src!=="https://app.test/assets/a%20b.png" || img.getAttribute("src")!=="a b.png" ||
           img.getAttribute("srcset")!==img.srcset || src.getAttribute("srcset")!==src.srcset)throw 2;
        picture.append(src,img);document.body.append(picture);
        img.removeAttribute("srcset");img.setAttribute("SRCSET","x 1x");
        src.setAttribute("srcset","y 2x");
        document.querySelector("base").remove();
        if(img.src!=="https://app.test/path/a%20b.png" || img.srcset!=="x 1x" || src.srcset!=="y 2x")throw 3;
        if("complete" in img || "currentSrc" in img || "naturalWidth" in img || "naturalHeight" in img)throw 4;
        for(const [type,name,node] of [[HTMLImageElement,"src",src],[HTMLImageElement,"srcset",src],
            [HTMLSourceElement,"srcset",img]]) {
            const d=Object.getOwnPropertyDescriptor(type.prototype,name);
            for(const f of [()=>d.get.call(node),()=>d.set.call(node,"z")]){
                try{f();throw 5}catch(e){if(!(e instanceof TypeError))throw e}
            }
        }
        </script>"#,
            isolated,
        );
        assert_eq!(page.errors(), 0, "{isolated}");
        let snap = page.snapshot(&Budget::new(8 << 20).unwrap()).unwrap();
        for (id, name, want) in [
            ("im", "src", "a b.png"),
            ("im", "srcset", "x 1x"),
            ("src", "srcset", "y 2x"),
        ] {
            assert_eq!(
                snap.node(by_id(&snap, id))
                    .unwrap()
                    .element()
                    .unwrap()
                    .attribute(name),
                Some(want)
            );
        }
        if isolated {
            super::isolate::release(KEY);
        }
    }
}

#[test]
fn favicon_references_use_the_live_base_and_domain_stays_with_the_document() {
    let baseline = super::isolate::empty_site_bytes();
    for isolated in [false, true] {
        let markup = r#"<base href="https://other.test/icons/">
            <link rel="icon$PAD" id=limit><link rel="icon$PAD " id=over>
            <link rel="shortcut ICON" href="first.png" id=icon>
            <link rel="alternate icon" id=alternate>
            <link rel=stylesheet id=style href="old.css"><link rel="icon stylesheet" id=mixed>
            <script>
            const icon=document.getElementById("icon"), alt=document.getElementById("alternate");
            if(document.domain!=="app.test"||icon.rel!=="shortcut ICON"||
               icon.href!=="https://other.test/icons/first.png")throw 1;
            icon.href="icon 2.png";alt.href="/dark.png";
            const limit=document.getElementById("limit");
            if(limit.rel.length!==128)throw 6;
            limit.href="exact.png";
            for(const [proto,name] of [[HTMLLinkElement.prototype,"href"],[HTMLLinkElement.prototype,"rel"],
                                      [Document.prototype,"domain"]]){
                const descriptor=Object.getOwnPropertyDescriptor(proto,name);
                try{descriptor.get.call(document.body);throw 7}catch(e){if(!(e instanceof TypeError))throw e}
                if(descriptor.set)try{descriptor.set.call(document.body,"/no");throw 8}catch(e){if(!(e instanceof TypeError))throw e}
            }
            if(icon.href!=="https://other.test/icons/icon%202.png")throw 2;
            document.querySelector("base").remove();
            if(icon.href!=="https://app.test/path/icon%202.png"||document.domain!=="app.test")throw 3;
            for(const node of [document.getElementById("style"),document.getElementById("mixed"),
                               document.getElementById("over"),document.createElement("link")]) {
                try{node.href="/changed";throw 4}catch(e){if(!(e instanceof TypeError))throw e}
            }
            if(Reflect.set(document,"domain","test")||document.domain!=="app.test")throw 5;
            </script>"#.replace("$PAD",&" ".repeat(124));
        let (_, _, mut page) = start(&markup, isolated);
        assert_eq!(page.errors(), 0, "{isolated}");
        let snap = page.snapshot(&Budget::new(8 << 20).unwrap()).unwrap();
        for (id, expected) in [
            ("icon", "icon 2.png"),
            ("alternate", "/dark.png"),
            ("limit", "exact.png"),
            ("style", "old.css"),
        ] {
            assert_eq!(
                snap.node(by_id(&snap, id))
                    .unwrap()
                    .element()
                    .unwrap()
                    .attribute("href"),
                Some(expected)
            );
        }
        drop(page);
        if isolated {
            super::isolate::release(KEY);
        }
        assert_eq!(super::isolate::site_bytes(), baseline);
    }
}

#[test]
fn public_form_edits_update_an_already_cached_collection() {
    for isolated in [false, true] {
        let (_, _, mut page) = start(
            r#"<form id=f><input id=c type=checkbox></form><script>
        const f=document.getElementById("f"),c=document.getElementById("c"),
            g=document.createElement("form"),q=document.createElement("input"),b=document.createElement("button");
        g.id="g";document.body.append(g,q,b);
        const a=f.elements,z=g.elements;
        if(a.length!==1)throw 1;
        q.setAttribute("form","f");
        if(a.length!==2 || a[1]!==q || q.form!==f)throw 2;
        q.setAttribute("form","g");
        if(a.length!==1 || q.form!==g || z.length!==1)throw 3;
        q.removeAttribute("form");
        if(z.length!==0 || q.form!==null || a.length!==1)throw 4;
        c.toggleAttribute("form",true);
        if(a.length!==0 || c.form!==null)throw 5;
        c.toggleAttribute("form",false);
        if(a.length!==1 || c.form!==f)throw 6;
        b.setAttribute("form","f");
        if(a.length!==2 || b.form!==f)throw 7;
        f.requestSubmit(b);
        </script>"#,
            isolated,
        );
        assert_eq!(page.errors(), 0, "{isolated}");
        assert!(page.take_submission().is_none());
        if isolated {
            super::isolate::release(KEY);
        }
    }
}

#[test]
fn private_controls_and_other_resources_remain_closed() {
    let mut p = page(
        r#"<form id=f><input type=hidden value=secret><input type=password value=password>
        <input autocomplete=cc-number value=card><input type=file><textarea></textarea><select></select></form>"#,
        false,
    );
    run(
        &mut p,
        r#"
        for(const field of document.querySelectorAll("input,textarea,select")) {
            for(const f of [()=>field.setAttribute("form","z"),()=>field.removeAttribute("form"),()=>field.toggleAttribute("form")]) {
                try{f();throw 1}catch(e){if(!(e instanceof TypeError))throw e}
            }
            if(field.getAttribute("form")!==null || field.getAttribute("value")!==null)throw 2;
        }
        for(const [tag,name] of [["source","src"],["iframe","src"],["input","src"],["video","src"],
            ["link","imagesrcset"],["form","action"],["button","formaction"],["img","crossorigin"]]){
            const item=document.createElement(tag);
            try{item.setAttribute(name,"x");throw 3}catch(e){if(!(e instanceof TypeError))throw e}
        }
        const x=document.createElement("div");
        for(const s of ["<img src=x>","<source srcset=x>","<input form=f>"]){
            try{x.innerHTML=s;throw 4}catch(e){if(!(e instanceof TypeError))throw e}
        }
    "#,
    );
}

#[test]
fn resource_events_target_live_images_only_and_grant_no_activation() {
    for isolated in [false, true] {
        let (mut host, mut store, mut page) = start(
            r#"<p id=x>.</p><form id=f><input type=file><img id=i src=img><img id=d src=gone></form><script>
        const i=document.getElementById('i'),d=document.getElementById('d'),x=document.getElementById('x'),f=document.getElementById('f');
        x.onload=()=>{throw 5};
        f.addEventListener('load',()=>{throw 1});
        f.addEventListener('error',()=>{throw 2});
        d.onerror=()=>{throw 3};
        i.onload=()=>{
            x.textContent+="L";
            d.remove();
            f.requestSubmit();
            navigator.credentials.get({publicKey:{challenge:new Uint8Array(32),rpId:location.hostname,
                timeout:120000,userVerification:"required"}}).catch(()=>x.textContent+="N");
        };
        i.onerror=e=>{
            if(!e.isTrusted || e.cancelable || e.bubbles || e.composed || e.target!==i ||
               e.currentTarget!==i || "message" in e || "url" in e || "data" in e)throw 4;
            x.textContent+="E";
        };
        </script>"#,
            isolated,
        );
        let budget = Budget::new(16 << 20).unwrap();
        let snap = page.snapshot(&budget).unwrap();
        let i = by_id(&snap, "i");
        for (node, loaded) in [
            (by_id(&snap, "x"), true),
            (i, true),
            (by_id(&snap, "d"), false),
            (i, false),
        ] {
            page.image_event(&mut store, &mut host, node, loaded)
                .unwrap();
        }
        assert_eq!(page.errors(), 0);
        assert!(page.take_submission().is_none());
        assert!(page.take_passkey().is_none());
        let snap = page.snapshot(&budget).unwrap();
        assert_eq!(first(&snap, by_id(&snap, "x")), ".LNE");
        store.close_tab(3);
        assert!(page.image_event(&mut store, &mut host, i, true).is_err());
        if isolated {
            super::isolate::release(KEY);
        }
    }
}

#[test]
fn only_detached_stylesheet_links_accept_the_loader_inputs() {
    for isolated in [false, true] {
        let (_, _, page) = start(
            r#"<link id=old rel=stylesheet href="original.css">
            <script>
            const link = document.createElement("link");
            link.rel="StyleSheet"; link.href="chunk.css"; link.crossOrigin="anonymous";
            if(link.href!=="https://app.test/path/chunk.css" || link.rel!=="StyleSheet"
               || link.crossOrigin!=="anonymous")throw 1;
            document.head.appendChild(link);
            const old = document.getElementById("old");
            old.remove();
            for (const [target,name,value] of [
                [old,"href","other.css"], [link,"href","other.css"],
                [link,"rel","icon"], [link,"crossOrigin",null],
                [document.createElement("link"),"rel","preload"],
                [document.createElement("link"),"rel","stylesheet icon"]]){
                try{target[name]=value;throw 2}catch(e){if(!(e instanceof TypeError))throw e}
            }
            </script>"#,
            isolated,
        );
        assert_eq!(page.errors(), 0, "{isolated}");
        drop(page);
        if isolated {
            super::isolate::release(KEY);
        }
    }
}

#[test]
fn slot_reuse_cannot_retarget_an_image_event() {
    for isolated in [false, true] {
        let (mut host, mut store, mut page) = start(
            r#"<img id=old><script>
            setTimeout(()=>{
                document.getElementById("old").remove();
                for(let i=0;i<128;i++)document.createElement("i");
                setTimeout(()=>{
                    for(let i=0;i<160;i++){
                        const next=document.createElement("img");
                        next.onload=()=>{throw 1};
                        document.body.append(next);
                    }
                },0);
            },0);
        </script>"#,
            isolated,
        );
        let budget = Budget::new(16 << 20).unwrap();
        let old = by_id(&page.snapshot(&budget).unwrap(), "old");
        for _ in 0..2 {
            assert!(page.run_due_timer(&mut store, &mut host).unwrap());
        }
        let current = page.snapshot(&budget).unwrap();
        assert!(current.nodes().any(|(id, n)| id.index() == old.index()
            && id != old
            && n.element().is_some_and(|e| e.name.as_str() == "img")));
        assert!(page.observes_images());
        page.image_event(&mut store, &mut host, old, true).unwrap();
        assert_eq!(page.errors(), 0);
        if isolated {
            super::isolate::release(KEY);
        }
    }
}

#[test]
fn document_capture_handler_removal_and_once_update_interest() {
    for isolated in [false, true] {
        let (mut host, mut store, mut page) = start(
            r#"<p id=x>.</p><img id=i src=x><script>
        const i=document.getElementById("i"),x=document.getElementById("x"),f=()=>{throw 1};
        i.addEventListener("load",f);i.addEventListener("load",f);i.removeEventListener("load",f);
        i.onerror=f;i.onerror=()=>{throw 2};i.onerror=null;
        setTimeout(()=>document.addEventListener("load",e=>{
            if(!e.isTrusted || e.target!==i || e.eventPhase!==1 || e.bubbles || e.cancelable || e.composed)throw 3;
            x.textContent+="captured";
        },{capture:true,once:true}),0);
        </script>"#,
            isolated,
        );
        assert!(!page.observes_images());
        assert!(page.run_due_timer(&mut store, &mut host).unwrap());
        assert!(page.observes_images());
        let budget = Budget::new(16 << 20).unwrap();
        let snap = page.snapshot(&budget).unwrap();
        page.image_event(&mut store, &mut host, by_id(&snap, "i"), true)
            .unwrap();
        assert!(!page.observes_images());
        assert_eq!(page.errors(), 0);
        let snap = page.snapshot(&budget).unwrap();
        assert_eq!(first(&snap, by_id(&snap, "x")), ".captured");
        if isolated {
            super::isolate::release(KEY);
        }
    }
}

#[test]
fn collected_wrappers_do_not_keep_images_observed() {
    for isolated in [false, true] {
        let (mut host, mut storage, mut page) = start(
            r#"<script>
            const held=document.createElement('img');
            held.onerror=()=>{};
            for(let n=0;n<90;n++){
                const item=document.createElement('img');
                item.onload=()=>item.alt;
            }
            setTimeout(()=>{
                held.onerror=null;
                for(let n=0;n<90;n++) document.createElement('img').onload=()=>{};
            },0);
        </script>"#,
            isolated,
        );
        assert!(page.observes_images());
        assert!(page.run_due_timer(&mut storage, &mut host).unwrap());
        assert!(!page.observes_images());
        assert_eq!(page.errors(), 0);
        if isolated {
            super::isolate::release(KEY);
        }
    }
}
