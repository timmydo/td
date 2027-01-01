use super::*;
use crate::isolate::{Child, Link, Peer, Service};
use std::cell::RefCell;
use td_alloc::{BudgetVec, Buffer};

struct Window<'a> {
    strings: bool,
    buf: BudgetVec<u8>,
    callback: &'a mut Service<'a>,
}
impl Host for Window<'_> {
    fn allow_compile_strings(&self) -> bool {
        self.strings
    }
    fn print(&mut self, _: StrView<'_>) {}
    fn now(&mut self) -> u64 {
        0
    }
    fn wall_time_ms(&mut self) -> i64 {
        0
    }
    fn random_u64(&mut self) -> u64 {
        42
    }
    fn deadline(&self) -> Option<u64> {
        None
    }
    fn cancelled(&self) -> bool {
        false
    }
}
impl Peer for Window<'_> {
    fn exchange(&mut self, msg: &[u8]) -> Result<&[u8], Termination> {
        (self.callback)(msg, &mut self.buf).ok_or(Termination::Cancelled)?;
        Ok(&self.buf)
    }
}
thread_local! {
    static SITE_BUDGET: Budget = Budget::new(128 << 20).unwrap();
    static SITE: RefCell<Child> = SITE_BUDGET.with(|b| RefCell::new(Child::new(b).unwrap()));
}
pub(super) fn site_bytes() -> usize {
    SITE_BUDGET.with(Budget::used)
}
pub(super) fn empty_site_bytes() -> usize {
    // Prime the child realm vector, whose capacity survives release.
    const KEY: u64 = 0x5741524d;
    drop(begin(KEY, "<script>0</script>"));
    release(KEY);
    site_bytes()
}
pub(super) fn relay(key: u64, req: &[u8], service: &mut Service<'_>) -> Option<Buffer<u8>> {
    let b = Budget::new(32 << 20).ok()?;
    let mut peer = Window {
        strings: true,
        buf: BudgetVec::new(&b).ok()?,
        callback: service,
    };
    let mut answer = BudgetVec::new(&b).ok()?;
    SITE.with(|site| site.borrow_mut().handle(key, req, &mut peer, &mut answer))
        .ok()?;
    Some(answer.freeze())
}

#[test]
fn string_permission_reaches_setup_before_page_code() {
    let b = Budget::new(32 << 20).unwrap();
    let mut host = Clock {
        strings: true,
        ..Clock::default()
    };
    let mut policy = crate::script::Policy::new(&b).unwrap();
    assert!(policy.header("script-src 'nonce-ok'"));
    let mut prepared = Session::prepare_with_policy(
        "<script nonce=ok>document.title='ran'</script>",
        &b,
        &mut host,
        false,
        "https://app.test/",
        Some(&policy),
        |_, _| false,
    )
    .unwrap()
    .unwrap();
    const KEY: u64 = 0xC590;
    prepared.isolate(Link {
        key: KEY,
        call: |key, msg, service| {
            assert_eq!(msg.get(3), Some(&0), "operation {:?}", msg.get(1));
            relay(key, msg, service)
        },
    });
    let session = prepared.start(options(), &mut host).unwrap();
    assert_eq!(session.errors(), 0);
    release(KEY);
}

/// Send the CREATE and SCRIPT packets directly, bypassing the renderer.
fn child_eval(slot: u8, peer_grant: bool, flag: u8) -> BudgetVec<u8> {
    use crate::isolate::{put, string, word};
    let b = Budget::new(64 << 20).unwrap();
    let mut peer = Window {
        strings: peer_grant,
        buf: BudgetVec::new(&b).unwrap(),
        callback: &mut |_, _| None,
    };
    let mut child = Child::new(&b).unwrap();
    let mut packet = BudgetVec::new(&b).unwrap();
    let mut reply = BudgetVec::new(&b).unwrap();
    put(&mut packet, &[slot, 0, 0, 0]).unwrap();
    put(&mut packet, &0_u64.to_le_bytes()).unwrap();
    child.handle(1, &packet, &mut peer, &mut reply).unwrap();
    assert_eq!(reply.as_slice(), &[0; 4]);

    packet.clear();
    put(&mut packet, &[slot, 1, 0, flag]).unwrap();
    put(&mut packet, &100_000_u64.to_le_bytes()).unwrap();
    word(&mut packet, 0).unwrap(); // No module ID.
    string(
        &mut packet,
        b"try { eval('true') } catch(e) { if (!(e instanceof EvalError)) throw e; false }",
    )
    .unwrap();
    child.handle(1, &packet, &mut peer, &mut reply).unwrap();
    reply
}

#[test]
fn string_permission_needs_the_peer_and_current_command() {
    assert!(matches!(child_eval(0, true, 1).as_slice(), [1, _, 1, _]));
    assert!(matches!(child_eval(0, true, 0).as_slice(), [1, _, 0, _]));
    assert!(matches!(child_eval(0, false, 1).as_slice(), [1, _, 0, _]));
}

#[test]
fn string_permission_cannot_be_forged_for_a_worker() {
    for slot in 1..=4 {
        assert!(matches!(child_eval(slot, true, 1).as_slice(), [1, _, 0, _]));
    }
}

#[test]
fn string_permission_requires_a_boolean_flag() {
    assert_eq!(child_eval(0, true, 2).as_slice(), &[7]);
}

#[test]
fn permission_to_compile_strings_is_checked_on_each_task() {
    for isolated in [false, true] {
        for initial in [false, true] {
            let b = Budget::new(32 << 20).unwrap();
            let mut host = Clock {
                strings: initial,
                ..Clock::default()
            };
            let markup = r#"<p id=x>.</p><script>
                const x=document.getElementById('x');
                function check() { try { x.textContent+=eval("'y'"); } catch(e) { x.textContent+= e.name==='EvalError'?'n':e.name; } }
                check(); setTimeout(check,0);
                const id=setInterval("x.textContent+='i'",0);
                setTimeout(()=>clearInterval(id),0);
            </script>"#;
            let mut queue =
                Session::prepare_scripts(markup, &b, &mut host, false, "https://app.test/")
                    .unwrap()
                    .unwrap();
            let key = 0xE7A1;
            if isolated {
                queue.isolate(Link { key, call: relay });
            }
            let mut s = queue.start(options(), &mut host).unwrap();
            host.strings = !initial;
            for _ in 0..3 {
                assert!(s.run_due_timer(&mut host).unwrap());
            }
            assert_eq!(s.next_timer_ms(), None);
            assert_timer_text(&mut s, if initial { ".yn" } else { ".nyi" });
            if isolated {
                release(key);
            }
        }
    }
}

fn begin(key: u64, body: &str) -> Session {
    let b = Budget::new(48 << 20).unwrap();
    let mut host = Clock {
        canvas: true,
        ..Clock::default()
    };
    let mut prepared = Session::prepare_scripts(body, &b, &mut host, false, "https://a.example/")
        .unwrap()
        .unwrap();
    prepared.isolate(Link { key, call: relay });
    assert!(prepared
        .enable_workers(&[WorkerScript {
            url: "https://a.example/w",
            source: r#"onmessage=e=>{
                const bytes=new TextEncoder().encode(String(e.data+1)+"😀");
                const split=bytes.length-2;
                const decoder=new TextDecoder("utf-8",{fatal:true});
                const head=decoder.decode(bytes.subarray(0,split),{stream:true});
                postMessage(head+decoder.decode(bytes.subarray(split)));
            }"#
        }])
        .unwrap());
    let mut session = prepared.start(options(), &mut host).unwrap();
    for _ in 0..50 {
        if !session.worker_pending() {
            break;
        }
        session.run_worker_slice(&mut host).unwrap();
    }
    assert!(!session.worker_pending());
    assert_eq!(session.errors(), 0);
    session
}
fn options() -> EngineOptions {
    EngineOptions {
        hash_key: [12, 13],
        stress: false,
        verify: false,
        print: false,
    }
}

#[test]
fn a_page_can_use_spare_module_space_and_release_it() {
    let baseline = empty_site_bytes();
    let mut session = begin(
        212,
        r#"<p id=out></p><script type=module>
            const buffer=new ArrayBuffer(35<<20);
            globalThis.held=buffer;
            document.querySelector('p').textContent=String(buffer.byteLength);
        </script>"#,
    );
    let b = Budget::new(1 << 20).unwrap();
    let doc = session.snapshot(&b).unwrap();
    assert_eq!(first(&doc, by_id(&doc, "out")), "36700160");
    assert!(site_bytes() >= baseline + (35 << 20));
    drop(session);
    release(212);
    assert_eq!(site_bytes(), baseline);
}

#[test]
fn ui_data_and_interest_cross_the_isolated_callback() {
    let mut s = begin(
        777,
        r#"<span id=b>wait</span><script>
        const b=document.getElementById("b");
        function check(e) {
            if(!(e instanceof MouseEvent)||!e.isTrusted||e.view!==window||e.clientX!==4.25||e.clientY!==7||
               e.pageX!==11.5||e.pageY!==38||!e.shiftKey||e.ctrlKey||!e.altKey||!e.metaKey||
               e.buttons!==2||e.button!==2||e.screenX!==0||e.screenY!==0)throw 1;
        }
        window.addEventListener("pointerdown",e=>{
            check(e);
            if(!(e instanceof PointerEvent)||e.pointerId!==1||!e.isPrimary||e.pointerType!=="mouse"||e.pressure!==0.5)throw 2;
            e.preventDefault();b.textContent="pointer";
        },{once:true});
        document.onwheel=e=>{
            check(e);
            if(!(e instanceof WheelEvent)||e.deltaX!==-3||e.deltaY!==2.5||e.deltaMode!==1||e.cancelable)throw 3;
            b.textContent+=" wheel";
            return false;
        };
        b.onclick=e=>{check(e);b.textContent+=" click";return false};
    </script>"#,
    );
    let mut host = Clock::default();
    let memory = Budget::new(4 << 20).unwrap();
    let b = by_id(&s.snapshot(&memory).unwrap(), "b");
    let data = UiEvent {
        client_x: 4.25,
        client_y: 7.,
        page_x: 11.5,
        page_y: 38.,
        button: 2,
        buttons: 2,
        shift: true,
        alt: true,
        meta: true,
        ctrl: false,
        delta_x: -3.,
        delta_y: 2.5,
    };
    assert!(s.ui_interest().has(UiKind::PointerDown));
    assert!(s.ui_event(&mut host, b, UiKind::PointerDown, data).unwrap());
    assert!(!s.ui_interest().has(UiKind::PointerDown));
    assert!(!s.ui_event(&mut host, b, UiKind::Wheel, data).unwrap());
    assert!(s.click_at(&mut host, b, None, data).unwrap());
    assert_eq!(s.errors(), 0);
    assert_eq!(
        first(&s.snapshot(&memory).unwrap(), b),
        "pointer wheel click"
    );
    drop(s);
    release(777);
}

#[test]
fn site_slots_cover_workers_callbacks_and_collection() {
    let mut s = begin(
        1,
        r#"<button id=out>wait</button><canvas id=c width=2 height=2></canvas>
    <script type=module>
    const el=document.getElementById('out'),w=new Worker('/w');
    const ctx=document.getElementById('c').getContext('2d');
    ctx.fillStyle='#123456';ctx.fillRect(0,0,2,2);
    if(ctx.getImageData(0,0,1,1).data[1]!==52)throw 1;
    const spare=document.createElement('p');
    spare.textContent=':alive';
    for(let i=0;i<128;i++)document.createElement('div');
    let n=0;
    for(let i=0;i<100000;i++)n++;
    w.onmessage=e=>el.textContent=e.data+spare.textContent;
    w.postMessage(n);
    el.onclick=e=>{e.preventDefault();el.textContent='clicked'};
    </script>"#,
    );
    let mut other = begin(
        2,
        "<p id=out></p><script>document.getElementById('out').textContent='other'</script>",
    );
    let memory = Budget::new(8 << 20).unwrap();
    let doc = s.snapshot(&memory).unwrap();
    let button = by_id(&doc, "out");
    assert_eq!(first(&doc, button), "100001😀:alive");
    assert!(s.click(&mut Clock::default(), button).unwrap());
    assert_eq!(first(&s.snapshot(&memory).unwrap(), button), "clicked");
    SITE.with(|site| site.borrow_mut().release(1));
    assert!(s.click(&mut Clock::default(), button).is_err());
    let doc = other.snapshot(&memory).unwrap();
    assert_eq!(first(&doc, by_id(&doc, "out")), "other");
    SITE.with(|site| site.borrow_mut().release(2));
}

#[test]
fn an_invalid_route_or_result_never_falls_back_to_local_code() {
    for invalid in [false, true] {
        let b = Budget::new(16 << 20).unwrap();
        let mut h = Clock::default();
        let mut prepared = Session::prepare_classics(
            "<script>document.title='unsafe'</script>",
            &b,
            &mut h,
            false,
        )
        .unwrap()
        .unwrap();
        prepared.isolate(Link {
            key: invalid as u64,
            call: |key, _, _| {
                if key == 0 {
                    return None;
                }
                Buffer::copy(&Budget::new(2048).ok()?, &[0, 0, 0, 1]).ok()
            },
        });
        assert!(prepared.start(options(), &mut h).is_err());
    }
}
pub(super) fn release(key: u64) {
    SITE.with(|site| site.borrow_mut().release(key));
}

#[test]
fn site_cannot_override_a_host_stop_or_sweep_during_setup() {
    for (key, stop) in [
        (0, Termination::Deadline),
        (1, Termination::Fault(Fault::Corrupt)),
        (2, Termination::Fault(Fault::Corrupt)),
    ] {
        let b = Budget::new(16 << 20).unwrap();
        let mut h = Clock::default();
        let mut prepared = Session::prepare_classics("<script>1</script>", &b, &mut h, false)
            .unwrap()
            .unwrap();
        prepared.isolate(Link {
            key,
            call: |key, msg, service| {
                let b = Budget::new(4096).ok()?;
                let mut out = BudgetVec::new(&b).ok()?;
                let setup = msg.get(1) == Some(&0);
                if key == 2 || !setup && key == 1 {
                    let req = b"B\x01\x02\x02\x05\0\0\0sweep\x01\0\0\0\0\0\0\0\0";
                    assert_eq!(service(req, &mut out).is_some(), key == 1);
                    assert!(service(req, &mut out).is_none());
                }
                let status: &[u8] = if setup {
                    &[0, 0, 0, 0]
                } else if key == 0 {
                    &[6]
                } else {
                    &[1, 0, 0, 2]
                };
                Buffer::copy(&b, status).ok()
            },
        });
        assert_eq!(prepared.start(options(), &mut h).err(), Some(stop));
    }
}

#[test]
fn site_cannot_start_a_detached_copied_parsed_or_already_started_script() {
    const KEY: u64 = 0x435350;
    thread_local! {static PROBES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };}
    let markup = r#"<div></div><script nonce=A>
        const s=document.createElement("script");
        const copy=s.cloneNode(false);
        s.src="/a";copy.src="/a";
        const box=document.querySelector("div");
        box.innerHTML="<script><\/script>";
        box.firstChild.src="/b";
        document.head.append(copy);
        const parser=document.currentScript;
        parser.src="/c";
        for(const node of [parser,box.firstChild,copy,s])node.getAttribute("probe");
        document.head.append(s);
        s.getAttribute("probe");
    </script>"#;
    let b = Budget::new(32 << 20).unwrap();
    let mut host = Clock::default();
    let mut policy = crate::script::Policy::new(&b).unwrap();
    assert!(policy.header("script-src 'nonce-A' 'strict-dynamic'"));
    let mut prepared = Session::prepare_cross_site(
        markup,
        &b,
        &mut host,
        true,
        "https://a.example/",
        Some(&policy),
        |_, _| false,
    )
    .unwrap()
    .unwrap();
    prepared.enable_dynamic_import(None);
    prepared.isolate(Link {
        key: KEY,
        call: |key, msg, service| {
            relay(key, msg, &mut |req, out| {
                // Send a start directly from the isolated site, bypassing
                // platform.js checks on the wrapper and its private state.
                if let Some(id) = req
                    .strip_prefix(b"B\x01\x03\x02\x0c\0\0\0getAttribute\x01")
                    .and_then(|args| args.strip_suffix(b"\x02\x05\0\0\0probe"))
                {
                    let mut start = b"B\x01\x02\x02\x0b\0\0\0addedScript\x01".to_vec();
                    start.extend_from_slice(id);
                    service(&start, out)?;
                    assert_eq!(out.get(6..), Some([2].as_slice())); // false
                    PROBES.set(PROBES.get() + 1);
                }
                service(req, out)
            })
        },
    });
    let mut session = prepared.start(options(), &mut host).unwrap();
    assert_eq!(session.errors(), 0);
    assert_eq!(PROBES.get(), 5);
    assert_eq!(
        host.steps
            .iter()
            .filter(|s| matches!(s, crate::script::Step::Added))
            .count(),
        1
    );
    assert!(session.take_import().unwrap().is_some());
    release(KEY);
}

#[test]
fn dom_exception_names_survive_the_site_wire() {
    const KEY: u64 = 0x444f4d;
    let s = begin(
        KEY,
        r#"<p id=out></p><script>
        const p=document.querySelector("p");
        for(const [action,name] of [
            [()=>p.removeChild(document.body),"NotFoundError"],
            [()=>p.appendChild(p),"HierarchyRequestError"],
            [()=>p.setAttribute("a b","x"),"InvalidCharacterError"],
            [()=>document.documentElement.outerHTML="","NoModificationAllowedError"]
        ]){
            try{action();throw 1}catch(e){if(!(e instanceof DOMException)||e.name!==name)throw e}
        }
    </script>"#,
    );
    drop(s);
    release(KEY);
}
