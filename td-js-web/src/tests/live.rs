use super::*;

fn page(source: &str, host: &mut Clock) -> Session {
    let s = Session::load_with_fetch(
        source,
        &Budget::new(48 << 20).unwrap(),
        EngineOptions {
            hash_key: [4, 5],
            stress: false,
            verify: false,
            print: false,
        },
        host,
        &Budget::new(8 << 20).unwrap(),
    )
    .unwrap()
    .unwrap();
    assert_eq!(s.errors(), 0);
    s
}

fn stream() -> FetchReply<'static> {
    FetchReply::Stream {
        headers: "",
        url: "https://example.org/path",
        status: 200,
        redirected: false,
    }
}

#[test]
fn live_headers_reach_the_reader_and_its_clone_before_the_first_chunk() {
    let mut host = Clock::default();
    let mut s = page(
        r#"<p id=x>.</p><script>
        const x=document.querySelector('p');
        fetch('path').then(async r=>{
            const c=r.clone();
            x.textContent=c.headers.get("x-field")+' '+r.headers.get("content-type");
            try { c.headers.delete("x-field"); }catch(e){x.textContent+=' '+e.name;}
            x.textContent+=' '+(await c.blob()).type;
        });
    </script>"#,
        &mut host,
    );
    let req = s.take_fetch().unwrap();
    let ticket = &req.ticket;
    let head = FetchReply::Stream {
        headers: "Content-Type:text/plain\nx-field:a\nx-field:b\n",
        url: "https://example.org/path",
        status: 200,
        redirected: false,
    };
    assert!(s.deliver_reply(&mut host, ticket, head).unwrap());
    assert_timer_text(&mut s, "a, b text/plain TypeError");
    for chunk in [&b"line"[..], &[]] {
        assert!(ticket.wants_chunk());
        assert!(s
            .deliver_reply(&mut host, ticket, FetchReply::Chunk(chunk))
            .unwrap());
    }
    assert_timer_text(&mut s, "a, b text/plain TypeError text/plain");
}

#[test]
fn a_live_empty_body_can_close_without_a_pull_and_release_the_slot() {
    let mut host = Clock::default();
    let mut s = page(
        r#"<p id=x>.</p><script>
        const x=document.querySelector("p");
        (async()=>{
          for(let i=0;i<6;i++){
            const r=await fetch("poll");
            if(r.status!==202 || r.body===null) throw 1;
            const twin=r.clone();
            const reader=r.body.getReader(), other=twin.body.getReader();
            await reader.closed;
            await other.closed;
            reader.releaseLock();
            other.releaseLock();
            if(r.bodyUsed || twin.bodyUsed || (await twin.text())!=="")throw 2;
            if((await r.clone().text())!=="" || !(await r.body.getReader().read()).done)throw 3;
            x.textContent+=i;
          }
        })().catch(e=>x.textContent+="error");
    </script>"#,
        &mut host,
    );
    for _ in 0..6 {
        let req = s.take_fetch().unwrap();
        let ticket = &req.ticket;
        let head = FetchReply::Stream {
            headers: "",
            url: "https://example.org/poll",
            status: 202,
            redirected: false,
        };
        assert!(s.deliver_reply(&mut host, ticket, head).unwrap());
        assert!(!ticket.wants_chunk());
        assert!(!s
            .deliver_reply(&mut host, ticket, FetchReply::Chunk(b"x"))
            .unwrap());
        assert!(s
            .deliver_reply(&mut host, ticket, FetchReply::Chunk(&[]))
            .unwrap());
        assert!(ticket.cancelled());
        assert!(!s
            .deliver_reply(&mut host, ticket, FetchReply::Chunk(&[]))
            .unwrap());
    }
    assert_timer_text(&mut s, ".012345");
}

#[test]
fn a_nonempty_live_body_still_needs_a_pull_to_end() {
    let mut host = Clock::default();
    let mut s = page(
        r#"<p id=x>.</p><script>
        const x=document.querySelector("p");
        fetch("path").then(async r=>{
            const reader=r.body.getReader();
            x.textContent+=(await reader.read()).value[0];
            setTimeout(async()=>{
                const end=await reader.read();
                if(end.done) x.textContent+="!";
            });
        });
    </script>"#,
        &mut host,
    );
    let req = s.take_fetch().unwrap();
    let ticket = &req.ticket;
    assert!(s.deliver_reply(&mut host, ticket, stream()).unwrap());
    assert!(ticket.wants_chunk());
    assert!(s
        .deliver_reply(&mut host, ticket, FetchReply::Chunk(b"A"))
        .unwrap());
    assert_timer_text(&mut s, ".65");
    assert!(!ticket.wants_chunk());
    assert!(!s
        .deliver_reply(&mut host, ticket, FetchReply::Chunk(&[]))
        .unwrap());
    assert!(!ticket.cancelled());
    s.run_due_timer(&mut host).unwrap();
    assert!(ticket.wants_chunk());
    assert!(s
        .deliver_reply(&mut host, ticket, FetchReply::Chunk(&[]))
        .unwrap());
    assert!(ticket.cancelled());
    assert_timer_text(&mut s, ".65!");
}

#[test]
fn a_live_reader_pulls_only_after_demand() {
    let mut host = Clock::default();
    let mut s = page(
        r#"<p id=x>.</p><script>
      const x=document.querySelector("p");
      fetch("path").then(async r=>{
        const reader=r.body.getReader();
        x.textContent+=r.status;
        setTimeout(async ()=>{
            const first=await reader.read();
            x.textContent+=first.value[0];
            await reader.cancel();
            await reader.closed;
            x.textContent+="!";
        });
      });
    </script>"#,
        &mut host,
    );
    let req = s.take_fetch().unwrap();
    assert!(req.allow_stream);
    let ticket = &req.ticket;
    assert!(s.deliver_reply(&mut host, ticket, stream()).unwrap());
    assert!(!ticket.cancelled() && !ticket.wants_chunk());
    assert!(!s
        .deliver_reply(&mut host, ticket, FetchReply::Chunk(b"x"))
        .unwrap());
    assert_timer_text(&mut s, ".200");
    s.run_due_timer(&mut host).unwrap();
    assert!(ticket.wants_chunk());
    assert!(s
        .deliver_reply(&mut host, ticket, FetchReply::Chunk(b"A"))
        .unwrap());
    assert!(ticket.cancelled());
    assert!(!s
        .deliver_reply(&mut host, ticket, FetchReply::Chunk(b"B"))
        .unwrap());
    assert_timer_text(&mut s, ".20065!");
}

#[test]
fn branch_cancel_keeps_the_other_reader_and_text_intact() {
    let mut host = Clock::default();
    let mut s = page(
        r#"<p id=x>.</p><script>
        const x=document.querySelector("p");
        fetch("path").then(async r=>{
            const a=r.clone(), b=r.clone();
            const reader=b.body.getReader();
            const first=reader.read(),second=reader.read();
            const text=a.text();
            await r.body.cancel();
            const bytes=(await first).value;
            bytes.fill(0);
            x.textContent+=(await second).value.length;
            x.textContent+=await text;
            await reader.closed;
            x.textContent+=(await reader.read()).done;
        });
    </script>"#,
        &mut host,
    );
    let req = s.take_fetch().unwrap();
    let ticket = &req.ticket;
    assert!(s.deliver_reply(&mut host, ticket, stream()).unwrap());
    for piece in [&[0xe2, 0x82][..], &[0xac, 0x21], &[]] {
        assert!(ticket.wants_chunk());
        assert!(s
            .deliver_reply(&mut host, ticket, FetchReply::Chunk(piece))
            .unwrap());
        assert_eq!(s.errors(), 0);
    }
    assert!(ticket.cancelled());
    assert_timer_text(&mut s, ".2€!true");
}

#[test]
fn async_iteration_stops_the_producer_without_more_pulls() {
    let mut host = Clock::default();
    let mut s = page(
        r#"<p id=x>.</p><script>
        const x=document.querySelector("p");
        fetch("path").then(async r=>{
            for await(const b of r.body){x.textContent+=b.length;break;}
            x.textContent+=r.body.locked;
        });
    </script>"#,
        &mut host,
    );
    let req = s.take_fetch().unwrap();
    let ticket = &req.ticket;
    assert!(s.deliver_reply(&mut host, ticket, stream()).unwrap());
    assert!(ticket.wants_chunk());
    assert!(s
        .deliver_reply(&mut host, ticket, FetchReply::Chunk(b"abc"))
        .unwrap());
    assert!(ticket.cancelled());
    assert_timer_text(&mut s, ".3false");
}

#[test]
fn abort_and_errors_wake_locked_readers_and_whole_body_consumers() {
    for abort in [true, false] {
        let mut host = Clock::default();
        let mut s = page(
            r#"<p id=x>.</p><script>
            const x=document.querySelector("p"), c=new AbortController();
            fetch("path",{signal:c.signal}).then(async r=>{
                const other=r.clone();
                const reader=r.body.getReader();
                const reason=p=>p.catch(e=>e.name);
                Promise.all([reason(reader.closed),reason(reader.read()),reason(other.text())])
                    .then(a=>x.textContent=a.join());
                setTimeout(()=>c.abort());
            });
        </script>"#,
            &mut host,
        );
        let req = s.take_fetch().unwrap();
        let ticket = &req.ticket;
        assert!(s.deliver_reply(&mut host, ticket, stream()).unwrap());
        assert!(ticket.wants_chunk());
        if abort {
            s.run_due_timer(&mut host).unwrap();
            assert_timer_text(&mut s, "AbortError,AbortError,AbortError");
        } else {
            let bytes =
                td_alloc::BudgetVec::filled(&Budget::new(1 << 20).unwrap(), 65537, 1).unwrap();
            assert!(s
                .deliver_reply(&mut host, ticket, FetchReply::Chunk(&bytes))
                .unwrap());
            assert_timer_text(&mut s, "TypeError,TypeError,TypeError");
        }
        assert!(ticket.cancelled());
    }
}

#[test]
fn releasing_a_waiting_reader_retains_the_frame_for_its_successor() {
    let mut host = Clock::default();
    let mut s = page(
        r#"<p id=x>.</p><script>
        const x=document.querySelector("p");
        fetch("path").then(async r=>{
            const reader=r.body.getReader();
            reader.read().catch(e=>x.textContent+=e.name);
            reader.releaseLock();
            const next=r.body.getReader();
            const value=(await next.read()).value[0];
            x.textContent+=value;
            await next.cancel();
        });
    </script>"#,
        &mut host,
    );
    let req = s.take_fetch().unwrap();
    let ticket = &req.ticket;
    assert!(s.deliver_reply(&mut host, ticket, stream()).unwrap());
    assert!(ticket.wants_chunk());
    assert_timer_text(&mut s, ".TypeError");
    assert!(s
        .deliver_reply(&mut host, ticket, FetchReply::Chunk(b"B"))
        .unwrap());
    assert!(ticket.cancelled());
    assert_timer_text(&mut s, ".TypeError66");
}

#[test]
fn eof_keeps_an_unread_empty_branch_consumable() {
    let mut host = Clock::default();
    let mut s = page(
        r#"<p id=x>.</p><script>
        const x=document.querySelector("p");
        fetch("path").then(async r=>{
            const b=r.clone();
            await r.text();
            const c=b.clone();
            x.textContent+=(await b.bytes()).length+(await c.text())+"!";
        });
    </script>"#,
        &mut host,
    );
    let req = s.take_fetch().unwrap();
    let ticket = &req.ticket;
    assert!(s.deliver_reply(&mut host, ticket, stream()).unwrap());
    assert!(ticket.wants_chunk());
    assert!(s
        .deliver_reply(&mut host, ticket, FetchReply::Chunk(&[]))
        .unwrap());
    assert!(ticket.cancelled());
    assert_timer_text(&mut s, ".0!");
}

#[test]
fn invalid_live_json_rejects_only_its_consumer_and_aborting_releases_the_slow_branch() {
    let mut host = Clock::default();
    let mut s = page(
        r#"<p id=x>.</p><script>
        const x=document.querySelector("p"), controller=new AbortController();
        fetch("path",{signal:controller.signal}).then(async r=>{
            const other=r.clone(), slow=r.clone();
            try{await r.json();}catch(e){
                if(!(e instanceof SyntaxError)||e instanceof DOMException)throw e;
                x.textContent=e.name;
            }
            const text=await other.text();
            x.textContent+=text;
            controller.abort();
            try{await slow.text();}catch(e){
                if(!(e instanceof DOMException)||e.code!==DOMException.ABORT_ERR)throw e;
                x.textContent+=e.name;
            }
            if(!slow.bodyUsed)throw 1;
            x.textContent+="!";
        });
    </script>"#,
        &mut host,
    );
    let req = s.take_fetch().unwrap();
    let ticket = &req.ticket;
    assert!(s.deliver_reply(&mut host, ticket, stream()).unwrap());
    assert!(s
        .deliver_reply(&mut host, ticket, FetchReply::Chunk(b"no"))
        .unwrap());
    assert!(s
        .deliver_reply(&mut host, ticket, FetchReply::Chunk(&[]))
        .unwrap());
    assert_eq!(s.errors(), 0);
    assert_timer_text(&mut s, "SyntaxErrornoAbortError!");
}

#[test]
fn live_members_replace_and_insert_around_viable_siblings() {
    let mut p = super::page("<main><a></a><b></b><i></i></main>", false);
    run(
        &mut p,
        r#"
        const m=document.querySelector("main"),a=m.firstChild,b=a.nextSibling,i=m.lastChild;
        const o=new MutationObserver(()=>{});
        o.observe(m,{childList:true});
        const t=document.createTextNode("x");
        if(m.replaceChild(t,b)!==b||b.parentNode||t.nextSibling!==i)throw 1;
        const record=o.takeRecords()[0];
        if(record.removedNodes[0]!==b||record.addedNodes[0]!==t)throw 2;
        t.before(a,b,"y");
        t.after("z",i);
        if(m.innerHTML!=="<a></a><b></b>yxz<i></i>")throw 3;
        b.replaceWith("A",b,a,t,"B");
        if(m.innerHTML!=="A<b></b><a></a>xByz<i></i>")throw 4;
        b.before(b,b,"C");
        b.after(b,a,b);
        if(m.innerHTML!=="A<a></a><b></b>CxByz<i></i>")throw 5;
        b.replaceWith();
        b.after("orphan");
        if(b.parentNode||m.innerHTML!=="A<a></a>CxByz<i></i>")throw 6;
        const f=document.createDocumentFragment();
        f.append("end",b);
        if(m.replaceChild(f,i)!==i||f.firstChild||b.parentNode!==m)throw 7;
        const c=document.createComment("c");
        b.replaceWith(c);
        c.after({toString(){c.remove();return "absent"}});
        if(m.textContent!=="ACxByzend")throw 8;
        for(const action of [()=>m.replaceChild(m,a),()=>a.replaceWith(m)]){
            try{action();throw 9}catch(e){if(!(e instanceof DOMException&&e.name==="HierarchyRequestError"))throw e}
        }
        try{m.replaceChild(c,b);throw 9}catch(e){
            if(!(e instanceof DOMException&&e.name==="NotFoundError"))throw e;
        }
    "#,
    );
}

#[test]
fn live_members_child_lists_update_during_iteration() {
    let mut p = super::page("<main>x<b id=b></b><!--comment--><i></i></main>", false);
    run(
        &mut p,
        r#"
        const m=document.querySelector("main"),els=m.children, all=m.childNodes;
        if(!(els instanceof HTMLCollection)||!(all instanceof NodeList)||els!==m.children||all!==m.childNodes||
           els.length!==2||all.length!==4||els.b!==all.item(1)||all.item(-1)!==null)throw 1;
        if(document.children[0]!==document.documentElement||all[0].childNodes.length)throw 2;
        let seen="";
        for(const el of els) {
            seen+=el.localName;
            if(seen==="b")m.append(document.createElement("em"));
        }
        if(seen!=="biem"||all.length!==5)throw 3;
        if(all.item({valueOf(){m.firstChild.remove();return 0}})!==els[0])throw 4;
        const f=document.createDocumentFragment(),list=f.childNodes;
        f.append("old");
        const old=list[0];
        f.textContent="new";
        if(old.data!=="old"||list[0].data!=="new"||list[0]===old)throw 5;
        m.replaceChildren(f);
        if(list.length||all.length!==1||all[0].data!=="new"||els.length||els[0]!==undefined)throw 6;
    "#,
    );
}

#[test]
fn live_members_class_and_name_lists_track_edits_and_moves() {
    let mut p = super::page(
        "<!doctype html><main class=a><b class='a b' name=group></b><input name=group></main>",
        false,
    );
    run(
        &mut p,
        r#"
        const m=document.querySelector("main"),b=m.firstChild,i=m.lastChild;
        const byClass=m.getElementsByClassName(" b\ta a "),byName=document.getElementsByName("group");
        if(!(byClass instanceof HTMLCollection)||byClass[0]!==b||byClass.length!==1||
           !(byName instanceof NodeList)||byName.length!==2||byName[1]!==i)throw 1;
        if(document.getElementsByClassName("a").length!==2||m.getElementsByClassName(" ").length||
           m.getElementsByClassName("A").length||document.getElementsByName("GROUP").length)throw 2;
        i.className="b a";
        if(byClass.item(1)!==i||byClass.item(2)!==null)throw 3;
        b.classList.remove("b");
        if(byClass[0]!==i)throw 4;
        b.setAttribute("NAME","other");
        if(byName[0]!==i||byName.length!==1)throw 5;
        m.remove();
        if(byName.length||byClass.length!==1)throw 6;
        i.removeAttribute("name");
        document.body.append(m);
        if(byName.length)throw 7;
        b.setAttribute("name","group");
        if(byName.item({valueOf(){b.remove();return 0}})!==null)throw 8;
        m.append(b);
        if([...byName][0]!==b)throw 9;
    "#,
    );
}

#[test]
fn live_members_inner_text_reads_visible_text_and_sets_line_breaks() {
    let mut p=super::page("<main>hello <b>world</b><br><span hidden>secret</span>more<style>css</style><script>code</script><input type=password value=private></main>",false);
    run(
        &mut p,
        r#"
        const m=document.querySelector("main");
        if(m.innerText!=="hello world\nmore")throw 1;
        m.innerText="a\rb\nc\r\nd";
        if(m.innerHTML!=="a<br>b<br>c<br>d"||m.innerText!=="a\nb\nc\nd")throw 2;
        m.innerText="<b>markup</b>";
        if(m.firstElementChild||m.textContent!=="<b>markup</b>")throw 3;
        m.innerText="";
        if(m.firstChild)throw 4;
        m.remove();
        m.innerText="detached";
        if(m.innerText!=="detached")throw 5;
    "#,
    );
}

#[test]
fn live_members_attached_lists_keep_the_owner_across_tasks() {
    let mut p = super::page("<body></body>", true);
    run(
        &mut p,
        r#"
        const root=document.createElement("div");
        root.innerHTML="<i class=x>word</i>";
        globalThis.kept=root.getElementsByClassName("x");
        globalThis.children=root.children;
        globalThis.nodes=root.childNodes;
    "#,
    );
    run(
        &mut p,
        r#"
        if(kept[0]!==nodes[0]||nodes.item(0)!==children[0]||kept[0].textContent!=="word")throw 1;
        nodes[0].remove();
        if(kept.length||nodes.length||children.length)throw 2;
    "#,
    );
}

#[test]
fn live_members_inner_text_preserves_pre_and_splits_blocks() {
    let mut p = super::page(
        "<main>  hello   <b>world</b><div>  line  </div><pre>  before\n  after  </pre></main>",
        false,
    );
    run(
        &mut p,
        r#"
        const m=document.querySelector("main");
        if(m.innerText!=="hello world\nline\n  before\n  after  ")throw 1;
        if(m.lastChild.innerText!=="  before\n  after  ")throw 2;
    "#,
    );
}

#[test]
fn live_review_fragment_is_operand_of_last_child_replacement() {
    let mut p = super::page("<body>", false);
    run(
        &mut p,
        r#"
        const f=document.createDocumentFragment(),b=document.createElement("b");
        f.append(b);
        b.replaceWith(f,"x");
        if(f.firstChild!==b||f.lastChild.data!=="x")throw 1;
    "#,
    );
}

#[test]
fn live_review_class_lookup_in_quirks_folds_only_ascii() {
    let mut p = super::page("<b class='Test Ä'></b>", false);
    run(
        &mut p,
        r#"
        const list=document.getElementsByClassName("TEST Ä");
        if(list.length!==1||document.getElementsByClassName("Test ä").length)throw 1;
        list[0].className="other";
        if(list.length)throw 2;
    "#,
    );
}

#[test]
fn live_review_inner_text_null_is_empty() {
    let mut p = super::page("<main>old</main>", false);
    run(
        &mut p,
        r#"
        const m=document.querySelector("main");
        m.innerText=null;
        if(m.firstChild)throw 1;
        m.innerText=undefined;
        if(m.textContent!=="undefined")throw 2;
    "#,
    );
}

#[test]
fn live_review_inner_text_falls_back_for_unrendered_roots() {
    let mut p = super::page(
        "<main hidden><div> x  <br> y </div></main><style>css</style>",
        false,
    );
    run(
        &mut p,
        r#"
        const div=document.querySelector("div"), style=document.querySelector("style");
        if(div.innerText!==div.textContent||style.innerText!=="css")throw 1;
    "#,
    );
}

#[test]
fn live_review_inner_text_makes_only_one_record_and_keeps_no_fragment() {
    let mut p = super::page("<main></main>", false);
    let before = p.dom.tree.live_nodes();
    run(
        &mut p,
        r#"
        const m=document.querySelector("main"),o=new MutationObserver(()=>{});
        o.observe(m,{childList:true});
        m.innerText="a\n".repeat(128);
        const records=o.takeRecords();
        if(records.length!==1||records[0].addedNodes.length!==256)throw 1;
    "#,
    );
    assert_eq!(p.dom.tree.record_count(), 1);
    assert_eq!(p.dom.tree.live_nodes(), before + 256);
}

#[test]
fn live_review_inner_text_refusal_does_not_keep_fresh_nodes() {
    let budget = Budget::new(32 << 20).unwrap();
    let limits = ParseLimits {
        nodes: 9,
        ..ParseLimits::default()
    };
    let (doc, _) = parse_with_options(
        "<main></main>",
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
    assert_eq!(p.dom.tree.live_nodes(), 5);
    run(
        &mut p,
        r#"
        const m=document.querySelector("main");
        try{m.innerText="a\nb\n";throw 1}catch(e){if(!(e instanceof RangeError))throw e}
        if(m.firstChild)throw 2;
    "#,
    );
    assert_eq!(p.dom.tree.live_nodes(), 5);
    assert!(!p.dirty());
    run(
        &mut p,
        r#"m.innerText="a\nb";if(m.innerHTML!=="a<br>b")throw 3;"#,
    );
    assert_eq!(p.dom.tree.live_nodes(), 8);
}

#[test]
fn inserted_breaks_are_registered_before_selector_and_list_reads() {
    let mut p = super::page("<main class=x></main>", false);
    run(
        &mut p,
        r#"
        const m=document.querySelector("main"),byName=document.getElementsByName("none");
        const byClass=document.getElementsByClassName("x");
        m.innerText="a\nb\rc";
        if(byClass[0]!==m||byName.length)throw 1;
        const br=document.querySelector("br"),last=m.querySelectorAll("br")[1];
        if(br.localName!=="br"||m.getElementsByTagName("br")[1]!==last)throw 2;
        last.className="x";
        if(byClass[1]!==last)throw 3;
        m.innerText="\n";
        if(document.querySelector("br").localName!=="br"||byClass.length!==1)throw 4;
    "#,
    );
}

#[test]
fn before_can_move_the_parent_fragment_of_the_first_viable_node() {
    let mut p = super::page("<body>", false);
    run(
        &mut p,
        r#"
        const f=document.createDocumentFragment(),b=document.createElement("b");
        f.append(b);
        b.before(f,"x");
        if(f.firstChild!==b||f.lastChild.data!=="x")throw 1;
        const a=document.createElement("a");
        f.prepend(a);
        b.before(a,f,"y");
        if(f.firstChild!==a||a.nextSibling!==b||f.lastChild.data!=="y")throw 2;
    "#,
    );
}

#[test]
fn inner_text_keeps_spaces_in_a_descendant_of_pre() {
    let mut p = super::page("<pre><span><code>  a   b  </code></span></pre>", false);
    run(
        &mut p,
        r#"
        const c=document.querySelector("code");
        if(c.innerText!=="  a   b  ")throw 1;
        document.body.append(c);
        if(c.innerText!=="a b")throw 2;
    "#,
    );
}
