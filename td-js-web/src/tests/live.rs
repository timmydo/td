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
        url: "https://example.org/path",
        status: 200,
        redirected: false,
    }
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
            try{await r.json();}catch(e){x.textContent=e.name;}
            const text=await other.text();
            x.textContent+=text;
            controller.abort();
            try{await slow.text();}catch(e){x.textContent+=e.name;}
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
