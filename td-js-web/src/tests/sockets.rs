use super::*;

fn grant(src: &str, host: &mut Clock) -> Session {
    grant_with_stress(src, host, false)
}

fn grant_with_stress(src: &str, host: &mut Clock, stress: bool) -> Session {
    let b = Budget::new(48 << 20).unwrap();
    let mut page = Session::prepare_scripts(src, &b, host, false, "https://t.example/a/page")
        .unwrap()
        .unwrap();
    assert!(page.enable_sockets().unwrap());
    page.start_with_fetch(
        EngineOptions {
            hash_key: [4, 5],
            stress,
            verify: stress,
            print: false,
        },
        host,
        &b,
    )
    .unwrap()
}

#[test]
fn shared_address_limit_for_websocket_construction() {
    let mut h = Clock::default();
    let mut session = grant(
        "<script>new WebSocket('/'+'x'.repeat(6000))</script>",
        &mut h,
    );
    assert_eq!(session.errors(), 0);
    assert_eq!(
        session.take_socket().unwrap().url.len(),
        "wss://t.example/".len() + 6000
    );
}

#[test]
fn shared_address_limit_counts_the_socket_scheme() {
    let mut h = Clock::default();
    let endpoint = "wss://t.example/";
    let fill = crate::address::MAX_URL - endpoint.len();
    for prefix in [endpoint, "/", "//t.example/"] {
        let source = format!(
            r#"<script>
        const full = "{prefix}"+"a".repeat({fill});
        new WebSocket(full.slice(0,-1));
        new WebSocket(full);
        try {{ new WebSocket(full+"b"); throw 1; }}
        catch(e) {{ if(e.name!=="SyntaxError") throw e; }}
    </script>"#
        );
        let mut session = grant(&source, &mut h);
        assert_eq!(session.errors(), 0);
        for length in [crate::address::MAX_URL - 1, crate::address::MAX_URL] {
            let ticket = session.take_socket().unwrap();
            assert_eq!(ticket.url.len(), length);
            assert!(ticket.url.starts_with(endpoint));
        }
        assert!(session.take_socket().is_none());
    }
}

#[test]
fn socket_grant_is_separate_and_never_uses_a_fetch_ticket() {
    let mut h = Clock::default();
    let mut s = grant(
        r#"<p id=x></p><script>
        const n=document.getElementById("x");
        for (const url of ["ws://t.example/","wss://other.test/","/#","http://t.example/"])
            try{new WebSocket(url);throw 1}catch(e){if(!(e instanceof DOMException&&e.name==="SyntaxError"))throw e}
        const socket=new WebSocket("chat");
        if(socket.url!=="wss://t.example/a/chat" || !(socket instanceof EventTarget) ||
            socket.readyState!==WebSocket.CONNECTING) throw 2;
        try{socket.send("early");throw 3}catch(e){if(e.name!=="InvalidStateError")throw e}
        socket.onopen=()=>{
            const data=new Uint8Array([1,2,3]);
            socket.send("hé");socket.send(data.subarray(1));socket.send(new Blob(["abc"]));
            data.fill(0);
            if(socket.bufferedAmount!==8)throw 4;
            n.textContent+="o";
        };
        socket.addEventListener("message",e=>{
            if(!e.isTrusted || e.target!==socket || e.origin!=="wss://t.example")throw 5;
            if(e.data instanceof Blob){n.textContent+=e.data.size;socket.binaryType="arraybuffer";}
            else if(e.data instanceof ArrayBuffer)n.textContent+=new Uint8Array(e.data)[0];
            else {n.textContent+=e.data;socket.close(3001,"ok");}
        });
        socket.onclose=e=>n.textContent+=e.code+e.reason+e.wasClean;
    </script>"#,
        &mut h,
    );
    assert_eq!(s.errors(), 0);
    assert!(s.take_fetch().is_none());
    let req = s.take_socket().unwrap();
    assert_eq!(req.url.as_str(), "wss://t.example/a/chat");
    let t = &req.ticket;
    assert!(!s
        .deliver_socket(&mut h, t, SocketEvent::Text("bad"))
        .unwrap());
    assert!(s.deliver_socket(&mut h, t, SocketEvent::Open).unwrap());
    assert!(!s.deliver_socket(&mut h, t, SocketEvent::Open).unwrap());
    assert!(matches!(s.take_socket_write(t),Some(SocketWrite::Text(v)) if v.as_str()=="hé"));
    assert!(matches!(s.take_socket_write(t),Some(SocketWrite::Bytes(v)) if *v==[2,3]));
    assert!(matches!(s.take_socket_write(t),Some(SocketWrite::Bytes(v)) if &*v==b"abc"));
    for e in [
        SocketEvent::Bytes(&[0, 0]),
        SocketEvent::Bytes(&[6]),
        SocketEvent::Text("x"),
    ] {
        assert!(s.deliver_socket(&mut h, t, e).unwrap());
    }
    assert!(!s
        .deliver_socket(&mut h, t, SocketEvent::Text("late"))
        .unwrap());
    assert!(
        matches!(s.take_socket_write(t),Some(SocketWrite::Close{code:Some(3001),reason}) if reason.as_str()=="ok")
    );
    assert!(s
        .deliver_socket(
            &mut h,
            t,
            SocketEvent::Closed {
                code: 3001,
                reason: "ok"
            }
        )
        .unwrap());
    assert!(t.cancelled());
    assert!(!s.deliver_socket(&mut h, t, SocketEvent::Failed).unwrap());
    assert_timer_text(&mut s, "o26x3001oktrue");
}

#[test]
fn socket_tickets_and_queues_are_bounded_to_one_session() {
    let mut h = Clock::default();
    let mut s = grant(
        r#"<p id=x></p><script>
        const n=document.getElementById("x");
        const a=new WebSocket("/a"), b=new WebSocket("wss://t.example/b");
        new WebSocket("/c");new WebSocket("/d");
        try{new WebSocket("/e");throw 1}catch(e){if(!(e instanceof RangeError))throw e}
        a.onopen=()=>{
            for(let i=0;i<32;i++)a.send("x");
            try{a.send("more");throw 2}catch(e){if(!(e instanceof RangeError))throw e}
            a.close();
        };
        b.onerror=()=>n.textContent+="e";
        b.onclose=e=>{n.textContent+=e.code;new WebSocket("/e")};
    </script>"#,
        &mut h,
    );
    assert_eq!(s.errors(), 0);
    let a = s.take_socket().unwrap().ticket;
    let b = s.take_socket().unwrap().ticket;
    let c = s.take_socket().unwrap().ticket;
    let d = s.take_socket().unwrap().ticket;
    assert!(s.take_socket().is_none());
    let mut other = grant("<script>new WebSocket('/x')</script>", &mut h);
    assert!(!other.deliver_socket(&mut h, &b, SocketEvent::Open).unwrap());
    s.deliver_socket(&mut h, &a, SocketEvent::Open).unwrap();
    s.deliver_socket(&mut h, &b, SocketEvent::Failed).unwrap();
    assert_timer_text(&mut s, "e1006");
    let replacement = s.take_socket().unwrap();
    assert_eq!(replacement.url.as_str(), "wss://t.example/e");
    assert!(!s.deliver_socket(&mut h, &b, SocketEvent::Open).unwrap());
    for _ in 0..32 {
        assert!(matches!(
            s.take_socket_write(&a),
            Some(SocketWrite::Text(_))
        ))
    }
    assert!(matches!(
        s.take_socket_write(&a),
        Some(SocketWrite::Close { code: None, .. })
    ));
    drop(s);
    assert!(replacement.ticket.cancelled() && a.cancelled() && c.cancelled() && d.cancelled());
}

#[test]
fn sockets_need_both_grants_https_and_no_policy_and_end_on_revocation() {
    let b = Budget::new(48 << 20).unwrap();
    let mut h = Clock::default();
    let options = EngineOptions {
        hash_key: [3, 4],
        stress: false,
        verify: false,
        print: false,
    };
    let no = "<script>if('WebSocket' in window)throw 1</script>";
    let policy = crate::script::Policy::new(&b).unwrap();
    let url = "https://t.example/";
    for (address, header) in [("http://t.example/", None), (url, Some(&policy))] {
        let mut p =
            Session::prepare_with_policy(no, &b, &mut h, false, address, header, |_, _| false)
                .unwrap()
                .unwrap();
        assert!(!p.enable_sockets().unwrap());
    }
    for fetch in [true, false] {
        let mut p = Session::prepare_scripts(no, &b, &mut h, false, url)
            .unwrap()
            .unwrap();
        if !fetch {
            assert!(p.enable_sockets().unwrap());
        }
        let s = Session::start(p, options, &mut h, false, fetch.then_some(&b)).unwrap();
        assert_eq!(s.errors(), 0);
    }
    let mut p = Session::prepare_scripts(
        "<script>new WebSocket('/')</script>",
        &b,
        &mut h,
        false,
        url,
    )
    .unwrap()
    .unwrap();
    assert!(p.enable_sockets().unwrap());
    let mut store = Storage::new(&b).unwrap();
    let mut s = store
        .start_with_fetch("https://t.example", 1, p, options, &mut h, &b)
        .unwrap()
        .unwrap();
    let t = s.take_socket().unwrap().ticket;
    store.close_tab(1);
    assert!(s
        .deliver_socket(&mut store, &mut h, &t, SocketEvent::Open)
        .is_err());
    assert!(t.cancelled());
}

#[test]
fn oversized_socket_messages_close_one_channel_and_refuse_large_sends() {
    let mut h = Clock::default();
    let mut s = grant(
        r#"<p id=x></p><script>
        const n=document.getElementById("x"), a=new WebSocket("/a");
        a.onopen=()=>{
            try{a.send("é".repeat(524289));throw 1}catch(e){if(!(e instanceof RangeError))throw e}
            try{a.close(3456,"é".repeat(62));throw 2}catch(e){if(!(e instanceof DOMException&&e.name==="SyntaxError"))throw e}
            if(a.bufferedAmount!==0 || a.readyState!==1)throw 3;
            n.textContent+="o";
        };
        a.onclose=e=>n.textContent+=e.code;
    </script>"#,
        &mut h,
    );
    let t = s.take_socket().unwrap().ticket;
    s.deliver_socket(&mut h, &t, SocketEvent::Open).unwrap();
    s.deliver_socket(&mut h, &t, SocketEvent::Bytes(&vec![0; 1048577]))
        .unwrap();
    assert!(t.cancelled());
    assert_eq!(s.errors(), 0);
    assert_timer_text(&mut s, "o1006");
}

#[test]
fn socket_close_arguments_are_checked_even_after_retirement() {
    let mut h = Clock::default();
    let mut s = grant_with_stress(
        r#"<base href="/dir/"><p id=x></p><script>
        const n=document.getElementById("x");
        const a=new WebSocket(" WSS://t.example/chat "), b=new WebSocket("other");
        if(b.url!=="wss://t.example/dir/other")throw 1;
        for(const code of [-64536,66536,NaN,Infinity]){
            try{a.close(code);throw 2}catch(e){if(!(e instanceof DOMException&&e.name==="InvalidAccessError"))throw e}
        }
        a.close(undefined,"no status");
        function tooLong(){
            for(const text of ["a".repeat(124),"é".repeat(62)]){
                try{a.close(1000,text);throw 3}catch(e){if(!(e instanceof DOMException&&e.name==="SyntaxError"))throw e}
            }
        }
        tooLong();
        a.onclose=()=>{tooLong();n.textContent+="a"};
        b.onclose=e=>n.textContent+=e.code;
    </script>"#,
        &mut h,
        true,
    );
    assert_eq!(s.errors(), 0);
    let a = s.take_socket().unwrap();
    let b = s.take_socket().unwrap();
    assert_eq!(a.url.as_str(), "wss://t.example/chat");
    assert!(
        matches!(s.take_socket_write(&a.ticket),Some(SocketWrite::Close{code:None,reason}) if reason.is_empty())
    );
    assert!(!s
        .deliver_socket(&mut h, &a.ticket, SocketEvent::Open)
        .unwrap());
    s.deliver_socket(&mut h, &a.ticket, SocketEvent::Failed)
        .unwrap();
    s.deliver_socket(&mut h, &b.ticket, SocketEvent::Open)
        .unwrap();
    s.deliver_socket(
        &mut h,
        &b.ticket,
        SocketEvent::Closed {
            code: 1005,
            reason: "bad",
        },
    )
    .unwrap();
    assert_timer_text(&mut s, "a1006");
    assert_eq!(s.errors(), 0);
}
